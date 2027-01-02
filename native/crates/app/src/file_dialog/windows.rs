//! Electron's file_dialog_win.cc: an IFileOpenDialog or IFileSaveDialog owned by the active window, with the title,
//! the button label, the filters and the default path of `ApplySettings`.

use std::path::PathBuf;

use futures::channel::oneshot;
use gpui::App;
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR};

use super::{FileDialog, FileDialogLock, default_filter, default_location, filter_specs};

pub(super) fn show_open_dialog(mut dialog: FileDialog, cx: &App) -> oneshot::Receiver<Vec<PathBuf>> {
    // dialogMainService.ts: "Ensure the path exists (if provided)".
    if dialog.default_path.as_ref().is_some_and(|path| !path.exists()) {
        dialog.default_path = None;
    }
    show(dialog, cx, open)
}

pub(super) fn show_save_dialog(dialog: FileDialog, cx: &App) -> oneshot::Receiver<Option<PathBuf>> {
    show(dialog, cx, save)
}

/// `acquireFileDialogLock`, then the dialog modal to the active window (`targetWindowId`), shown after this update
/// returns; a failed or cancelled dialog answers nothing, as `ShowOpenDialogSync` returns false for any failed HRESULT.
fn show<T: Default + 'static>(dialog: FileDialog, cx: &App, run: fn(&FileDialog, Option<HWND>) -> windows::core::Result<T>) -> oneshot::Receiver<T> {
    let (sender, receiver) = oneshot::channel();
    // SAFETY: reads the calling thread's active window, GPUI's windows live on this thread.
    let owner = Some(unsafe { GetActiveWindow() }).filter(|owner| !owner.is_invalid());
    let Some(lock) = FileDialogLock::acquire(owner.map(|owner| owner.0 as usize), &dialog) else {
        let _ = sender.send(T::default());
        return receiver;
    };
    let open = crate::dialog::OpenDialog::new();
    cx.foreground_executor()
        .spawn(async move {
            let picked = match run(&dialog, owner) {
                Ok(picked) => picked,
                Err(error) => {
                    if error.code() != ERROR_CANCELLED.to_hresult() {
                        eprintln!("[file_dialog] Windows file dialog failed: {error}");
                    }
                    T::default()
                }
            };
            drop((lock, open));
            let _ = sender.send(picked);
        })
        .detach();
    receiver
}

struct ComApartment(std::marker::PhantomData<*const ()>);

impl ComApartment {
    fn enter() -> windows::core::Result<Self> {
        // SAFETY: the reserved argument is null. The thread-bound guard balances both S_OK and S_FALSE.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: pairs with this thread's successful CoInitializeEx in `enter`, after the picker is dropped.
        unsafe { CoUninitialize() };
    }
}

fn open(dialog: &FileDialog, owner: Option<HWND>) -> windows::core::Result<Vec<PathBuf>> {
    let mut options = FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST;
    if dialog.folders {
        options |= FOS_PICKFOLDERS;
    }
    if dialog.multiple {
        options |= FOS_ALLOWMULTISELECT;
    }
    let _com = ComApartment::enter()?;
    // SAFETY: COM calls on an STA thread initialized above (or earlier by GPUI's OleInitialize).
    unsafe {
        let picker: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
        picker.SetOptions(options)?;
        apply_settings(&picker, dialog);
        picker.Show(owner)?;
        let items = picker.GetResults()?;
        let mut paths = Vec::new();
        for index in 0..items.GetCount()? {
            paths.push(item_path(&items.GetItemAt(index)?)?);
        }
        Ok(paths)
    }
}

fn save(dialog: &FileDialog, owner: Option<HWND>) -> windows::core::Result<Option<PathBuf>> {
    let _com = ComApartment::enter()?;
    // SAFETY: STA initialized above. The picker and its shell items drop before the apartment guard.
    unsafe {
        let picker: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_ALL)?;
        picker.SetOptions(FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_OVERWRITEPROMPT)?;
        apply_settings(&picker, dialog);
        picker.Show(owner)?;
        Ok(Some(item_path(&picker.GetResult()?)?))
    }
}

/// `ApplySettings`, which ignores the HRESULTs of these calls.
unsafe fn apply_settings(picker: &IFileDialog, dialog: &FileDialog) {
    let (folder, name) = default_location(dialog.default_path.as_deref());
    let specs = filter_specs(&dialog.filters);
    let wide: Vec<(HSTRING, HSTRING)> = specs.iter().map(|(name, spec)| (HSTRING::from(name), HSTRING::from(spec))).collect();
    let filter_specs: Vec<COMDLG_FILTERSPEC> = wide.iter().map(|(name, spec)| COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) }).collect();
    // SAFETY: the strings outlive the calls, which copy them.
    unsafe {
        let _ = picker.SetFileName(&HSTRING::from(name.unwrap_or_default()));
        if let Some(title) = &dialog.title {
            let _ = picker.SetTitle(&HSTRING::from(title));
        }
        if let Some(label) = &dialog.button_label {
            let _ = picker.SetOkButtonLabel(&HSTRING::from(crate::dialog::windows_mnemonic(label)));
        }
        let _ = picker.SetFileTypes(&filter_specs);
        if let Some(index) = default_filter(&specs) {
            // SetFileTypeIndex is one-based; SetDefaultExtension takes a bare extension without `*.` or `;`.
            let _ = picker.SetFileTypeIndex(index as u32 + 1);
            if let Some(ext) = default_extension(&specs[index].1) {
                let _ = picker.SetDefaultExtension(&HSTRING::from(ext));
            }
        }
        if let Some(folder) = folder
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(folder.as_path()), None)
        {
            let _ = picker.SetFolder(&item);
        }
    }
}

fn default_extension(spec: &str) -> Option<&str> {
    spec.split(';')
        .next()
        .map(|part| part.trim().trim_start_matches('*').trim_start_matches('.'))
        .filter(|ext| !ext.is_empty() && *ext != "*" && !ext.contains('*'))
}

unsafe fn item_path(item: &IShellItem) -> windows::core::Result<PathBuf> {
    // SAFETY: the name is the shell's allocation, freed once read.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(name.to_hstring().to_os_string());
        CoTaskMemFree(Some(name.0 as _));
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Com::COINIT_MULTITHREADED;
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItemTextW, IDOK, PostMessageW, WM_COMMAND};

    use super::*;

    /// Shows the dialog on a thread of its own, reads its OK button's label and presses it.
    fn accept<T: Send + 'static>(dialog: FileDialog, run: fn(&FileDialog, Option<HWND>) -> windows::core::Result<T>) -> (String, T) {
        let title = dialog.title.clone().unwrap();
        let shown = std::thread::spawn(move || {
            // Start without COM. Opening the picker must enter the STA and release it before returning.
            let result = run(&dialog, None);
            // SAFETY: on this same fresh thread, a switch to an MTA succeeds only after the STA is gone.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().unwrap();
            // SAFETY: balances the successful call above.
            unsafe { CoUninitialize() };
            result
        });
        let window = crate::dialog::wait_for_dialog(&title);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut label = [0u16; 64];
        // The dialog fills its controls after it is created: OK gets its label, then takes IDOK, a little later.
        let length = loop {
            // SAFETY: the buffer outlives the call, which writes at most its length.
            let length = unsafe { GetDlgItemTextW(window, IDOK.0, &mut label) };
            if length > 0 {
                break length;
            }
            assert!(std::time::Instant::now() < deadline, "no OK label in {title}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        while !shown.is_finished() {
            assert!(std::time::Instant::now() < deadline, "{title} stays open");
            // SAFETY: a posted message, also to a window closed meanwhile.
            let _ = unsafe { PostMessageW(Some(window), WM_COMMAND, WPARAM(IDOK.0 as usize), LPARAM(0)) };
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        (String::from_utf16_lossy(&label[..length as usize]), shown.join().unwrap().unwrap())
    }

    /// file_dialog_win.cc `ApplySettings`: the title, the `&` button label and the default path's folder and name.
    #[test]
    fn the_dialogs_pick_the_default_path_under_the_button_label() {
        let folder = std::env::temp_dir().join(format!("file-dialog-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "").unwrap();
        let real = |path: &std::path::Path| std::fs::canonicalize(path).unwrap();
        let dialog = |title: &str, default_path: PathBuf| FileDialog { title: Some(title.to_owned()), button_label: Some("&&Pick".to_owned()), filters: vec![("Text".to_owned(), vec!["txt".to_owned()])], default_path: Some(default_path), ..FileDialog::default() };

        let (label, picked) = accept(FileDialog { files: true, ..dialog("Open File Test", folder.join("a.txt")) }, open);
        assert_eq!((label, picked.iter().map(|path| real(path)).collect::<Vec<_>>()), ("&Pick".to_owned(), vec![real(&folder.join("a.txt"))]));
        let (_, picked) = accept(FileDialog { folders: true, ..dialog("Open Folder Test", folder.clone()) }, open);
        assert_eq!(picked.iter().map(|path| real(path)).collect::<Vec<_>>(), [real(&folder)]);
        let (label, saved) = accept(dialog("Save Test", folder.join("b")), save);
        assert_eq!((label, saved.map(|path| path.parent().map(real).unwrap().join(path.file_name().unwrap()))), ("&Pick".to_owned(), Some(real(&folder).join("b.txt"))));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn default_extension_strips_wildcards_and_extra_patterns() {
        assert_eq!(default_extension("*.txt"), Some("txt"));
        assert_eq!(default_extension("*.ts;*.tsx"), Some("ts"));
        assert_eq!(default_extension("*.*"), None);
        assert_eq!(default_extension(""), None);
        assert_eq!(default_extension("*.tar.gz"), Some("tar.gz"));
    }
}
