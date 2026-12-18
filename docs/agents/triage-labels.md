# Triage Labels

The skills speak in terms of five canonical triage roles. This file maps those roles to the actual label strings used in this repo's issue tracker.

| Label in mattpocock/skills | Label in our tracker | Meaning                                  |
| -------------------------- | -------------------- | ---------------------------------------- |
| `needs-triage`             | `needs-triage`       | Maintainer needs to evaluate this issue  |
| `needs-info`               | `needs more info`    | Waiting on reporter for more information |
| `ready-for-agent`          | `ready-for-agent`    | Fully specified, ready for an AFK agent  |
| `ready-for-human`          | `ready-for-human`    | Requires human implementation            |
| `wontfix`                  | `wontfix`            | Will not be actioned                     |

When a skill mentions a role (e.g. "apply the AFK-ready triage label"), use the corresponding label string from this table.

An issue that shows on some platforms only gets one label per affected platform: `platform:linux`, `platform:macos`, `platform:windows`. An issue on every platform, including one filed as All/Cross-platform, gets none. These three are the platform labels. `area:performance` is the performance label. The bare names `linux`, `macos`, `windows` and `performance` are not this taxonomy. The bug report asks for the platform and the area, and `.github/workflows/issue-labels.yml` sets `platform:*` and `area:*` from those answers. The same workflow adds `bug` or `feat` and `needs-triage` to an issue opened with a form's text outside the web form (`gh`, the API), which GitHub leaves unlabeled.

The area labels, the layer labels (`layer:native`, `layer:port`, `layer:infra`), the signal labels (`risk:high`, `needs-repro`), the area-to-codebase map and the definition of ready for `ready-for-agent` are in [AGENTS.md](../../AGENTS.md). `.github/workflows/labeler.yml` applies the layer and area labels to a pull request from `.github/labeler.yml`.

Edit the "Label in our tracker" column to match whatever vocabulary you actually use.
