# Architecture

Envarso is a Tauri 2 desktop app. It has two halves that ship together in one binary:

- **`ui/`**, a no-build frontend. It uses plain ES modules served as they are, and draws the window.
- **`src-tauri/`**, the Rust core. It owns the store file, the disk, the clipboard, the native dialogs and the
  network.

The webview reaches the core only through the commands registered in `src-tauri/src/main.rs`. Its capability
file (`src-tauri/capabilities/default.json`) grants nothing beyond `core:default`, so it has no filesystem,
dialog, clipboard or shell access of its own. The CSP in `tauri.conf.json` allows only the app's own scripts.

```mermaid
flowchart LR
  subgraph Webview["Webview · ui/"]
    V["features/* views"] -->|data-act · data-input · data-form| H["features/* handlers"]
    H --> S["app.js state S"] --> V
    H --> API["api.js"]
  end
  API -->|invoke| C["commands/* (IPC)"]
  C --> I["state.rs Inner: session · config · staged tokens"]
  C --> CORE["store · envfile · envpath · crypto"]
  CORE --> DISK[("envarso.store + .bak · config.json · .env*.local")]
  C --> CLIP["clipboard.rs"]
  C -. "events: env-file-dropped · env-drop-error · update-available" .-> H
  C --> U["update.rs"] --> GH["api.github.com"]
```

## Module map

### Rust core: `src-tauri/src/`

| File | What it owns |
|---|---|
| `main.rs` | Builds the app: plugins (single instance, dialog, opener), boot-time state, the drag-and-drop hook and the command list. It also sets the Windows title-bar colours. |
| `state.rs` | Holds the in-memory state, meaning the session (unlocked, locked or corrupt), the config, and the tokens for picked files and write targets. At startup it moves an Envarsa library to Envarso's folder and file names. It also resolves the store location (`ENVARSO_STORE_PATH`, then a location chosen in an earlier version, then `Envarso Data` beside a downloaded build, otherwise app data, which in the Flatpak is the sandbox's own data folder), finds the store an installed copy of Envarsa kept (`com.envarsa.app`) for the first-run copy offer, loads `config.json` forgivingly, and seeds demo data (`ENVARSO_DEMO`, from `demo.json`). |
| `store.rs` | Defines the store file: its format, serialization, `open` (plain or age), `save` with a `.bak`, `write_atomic`, `align_backup`, and `merge_import` for imports. |
| `envfile.rs` | The `.env` line model (`Line`), which is also the editor's wire format. Covers parsing, serialization, value quoting, and the merge that writes `.env.local` and reports its changes in the same pass. |
| `envpath.rs` | Classifies a file name as writable (`.env*.local`), an example (never written) or other, and gives the refusal text for the last two. |
| `crypto.rs` | age passphrase encryption. An encrypted store is a plain age file. |
| `clipboard.rs` | Copying a secret and clearing it after 30 s. On Windows: history and cloud exclusion, and retry with backoff. On Linux: GTK's clipboard, where Envarso serves the value itself. |
| `channel.rs` | How this copy was installed (direct download, Microsoft Store or Flatpak), detected once. It answers whether updates come through a store and whether the app runs sandboxed. |
| `update.rs` | The opt-in update check and the only network code. It holds the three update commands, and compares against Tauri's version of the build (`package_info().version`). |
| `commands/mod.rs` | Plumbing shared by the commands: `with_store`, `mutate`, `dialog_path`, `host_path` and `read_text_capped`. |
| `commands/session.rs` | Status, unlock, lock, the three protection changes (through `reprotect`) and restoring a backup. |
| `commands/library.rs` | Listing, the project view with reuse badges, capture (from a paste, a picked file or a dropped file), the editor, project edits, delete, and restoring an older snapshot. |
| `commands/secrets.rs` | Reveal, and copy to the clipboard. |
| `commands/export.rs` | Exporting a snapshot or a copy of the store, and the whole `.env.local` write: staging, the write plan, preview and write. |
| `commands/transfer.rs` | Revealing the store file, moving a store from a location chosen in an earlier version back to the default (the old file is left in place), copying an installed copy's library on a download's first run, and importing another store. |
| `commands/tests.rs` | Every command end to end, over a real store in a temp folder, through Tauri's mock app. |

`tests/glib_variant_str_iter.rs` checks glib's string-array iterator, the subject of RUSTSEC-2024-0429, which the release workflow runs with release optimizations.

### Frontend: `ui/`

| File | What it owns |
|---|---|
| `index.html`, `styles.css` | The page shell and the one stylesheet. |
| `js/api.js` | One wrapper per command. This is the only file that calls `invoke`. Outside Tauri it loads `mock.js` first. |
| `js/app.js` | The state `S`, rendering, dialogs, toasts, the `run` and `busy` handler wrappers, and data loading. Features import it; it imports no feature. |
| `js/main.js` | Merges each feature's `{ modals, actions, inputs, forms }` into the dispatch tables, wires DOM and Tauri events, and boots. Nothing imports it. |
| `js/kit.js`, `js/util.js` | Shared view parts and icons, and plain text helpers. |
| `js/features/*.js` | Each feature's markup and handlers together: `library`, `capture`, `write`, `editor`, `import`, `settings`. |
| `js/mock.js` | Canned responses for opening `ui/` in a plain browser. It never activates inside the app. |

### Around them

| Path | What it is |
|---|---|
| `tools/check-contract.sh` | Checks that `api.js` and the command list match, that the mock answers every command, that emitted and handled events match, and that every `data-*` key has a handler. |
| `.github/workflows/ci.yml` | On every pull request: `cargo fmt --check`, `cargo test` and the contract script on Linux, and `cargo test` on Windows. |
| `.github/workflows/release.yml` | Tagged releases: the portable Windows exe and the MSIX, the engine tests and the AppImage on Linux, and the Flatpak bundle (through `flatpak.yml`). The exe, the AppImage and the bundle are attached to the GitHub Release. After publishing, it redeploys the website and starts `publish.yml` in `terminalis/terminalis.github.io`, which adds the bundle to the signed Flatpak repository. |
| `.github/workflows/flatpak.yml` | Builds and lints the Flatpak bundle in Flathub's CI image, on pull requests that touch the packaging or the dependencies, and for `release.yml`. |
| `tools/package-msix.ps1`, `Package.appxmanifest`, `Assets/` | Microsoft Store packaging. |
| `flatpak/`, `tools/flatpak-cargo-sources.sh` | The Flatpak: its manifest, desktop file and metainfo, and the script that lists every crate in `Cargo.lock` as a source for the offline build. The app identifier is `io.github.terminalis.Envarso` on every platform, the same as the Flatpak ID. `flatpak/README.md` covers building, linting and how the bundle reaches users. |
| `website/` | envarso.com, published by `pages.yml`, which fills the newest release's version into the download links; `release.yml` redeploys it after each release. |

## From the webview to disk

A user action goes around one loop. **Action, then state, then render:**

1. Views draw HTML whose buttons, inputs and forms carry `data-act`, `data-input` or `data-form`.
2. `main.js` sends each event to the handler registered under that key.
3. The handler calls `api.js`, which invokes a command.
4. The command locks the state (`AppState::with`) and works on the unlocked store through one of two helpers.
   - `with_store` reads it.
   - `mutate` changes a copy of the store and saves it with `store::save`. Only then does it replace the live
     store, so a failed save changes nothing.
5. The handler updates `S` and re-renders.

`store::save` works in three steps:

1. Serialize the store as pretty JSON, and encrypt it with age when the store is protected.
2. Copy the current file to `envarso.store.bak`.
3. Write the new bytes through `write_atomic` (temp file, fsync, rename).

`.env.local` writes and `config.json` also go through `write_atomic`.

**Native dialogs** run on a worker thread through `dialog_path`. Cancelling returns `None`. On Linux they go
through the desktop portal, which is how the Flatpak sees the user's files.

**Drag and drop** is a window event, not a command. Rust reads the dropped file, stages it, and emits a
finished payload. It does so in a task, because asking the Documents portal for the file's host path is async.

## Events

These go from the core to the webview. The contract script checks that every emitted event has a handler.

| Event | Emitted by | Payload |
|---|---|---|
| `env-file-dropped` | `library::handle_drop` | A picked file: `{ token, path, dir, nameGuess, text }`. `path` is for display only. |
| `env-drop-error` | `library::handle_drop` | An error message. |
| `update-available` | `update::maybe_spawn_auto_check` | The newer version, as a string. |

The UI also listens to Tauri's own `tauri://drag-enter`, `tauri://drag-leave` and `tauri://drag-drop` events to
show and hide the drop zone.

## The token-staging protocol

The webview never sends the core a filesystem path. When the user picks a file, Rust keeps the path in
`state.rs` and hands the webview an opaque token. Later commands accept only that token.

| Slot in `Inner` | Staged by | Redeemed by |
|---|---|---|
| `pending_source` | `pick_env_file`, drag and drop | `capture` (`sourceToken`), which records where the snapshot came from |
| `pending_import` | `pick_import_store` | `inspect_import`, `apply_import` |
| `pending_target` | `stage_write_target`, `pick_write_target` | `preview_write`, `write_env_local` |
| `pending_example` | `pick_example_file`, which also holds the example's text; `pick_write_target` with the example's token moves its destination | `preview_write`, `write_env_local` |

Four rules apply to every slot:

- **One per slot.** A new pick replaces only its own slot. That keeps the write dialog's two tabs independent.
- **Must match.** A token that doesn't match its slot is refused, for example "that write is no longer staged".
- **The token decides the write.** A token from the example slot fills that example; one from the target slot
  writes the snapshot, merged into an existing file when `merge` is true. `merge` doesn't apply to examples.
- **A finished write clears both write slots.** The dialog has closed, so neither token is valid any more.

Paths do travel the other way, for display. The one path the user types is the project folder (`pathHint`),
which is plain text they own. `stage_write_target` uses it as a fallback for the default `.env.local`
location. The dialog shows the resulting path, and the name guard still applies.

**In the Flatpak** the sandbox can write a file only where the user chose it in a save dialog, so each write
target comes from one. `stage_write_target` stages nothing and returns the remembered folder with
`pickRequired`; `pick_example_file` stages the example's text with no destination yet. In both tabs
`pick_write_target` then opens the save dialog in that folder with `.env.local` filled in. Picked and dropped
files arrive as Documents-portal paths (`/run/user/<uid>/doc/<id>/<name>`), and are read and written
there. The path shown is the host path the portal reports (`host_path`), or the portal path when it can't
say. A snapshot's recorded source is that host path, or nothing when the portal can't say.

## Invariants

These are the rules the code keeps. Refactors may change how one is enforced, never what it guarantees. Each
place that enforces a rule names it in a comment.

| Name | Rule | Enforced in |
|---|---|---|
| **PATHS-STAY-IN-CORE** | Nothing is read, imported or written at a path the webview supplies. Picks and drops become tokens (see above). Two paths the webview does send never select a file: `pick_write_target`'s folder only sets where the dialog opens, and the project folder is text the user typed. | `state.rs` token slots; `commands/*` |
| **VALUES-ON-REVEAL** | Listings carry keys and structure, never values. Malformed lines are masked too, since they may hold a secret. A value crosses on an explicit reveal, and into the editor when the user opens it (`edit_lines`). A copy goes from the core straight to the clipboard. | `library::get_project` (`LineView`), `secrets.rs` |
| **CLIPBOARD-CLEARS** | A copied secret stays out of Windows clipboard history and the cloud clipboard, and is cleared after 30 s. The clear happens only if it is still the latest copy and the clipboard still holds it. On Linux the copy goes through GTK's clipboard: Envarso serves the value on each paste and stops after 30 s, so a later paste gets nothing even when Envarso isn't focused. It clears the clipboard then only if it still owns it. | `clipboard.rs` |
| **WRITES-ONLY-LOCAL** | The only file Envarso writes into a project tree is a `.env*.local`, and only on an explicit write. It is checked on the final path, just before writing. An example file is only ever read. | `envpath.rs`, `export::guard_writable_local` |
| **ATOMIC-WRITES** | The store, `config.json` and `.env.local` are written through a temp file, fsync and rename, so a crash can't leave a torn file. The store keeps a `.bak` of its previous version. | `store::write_atomic`, `store::save` |
| **MEMORY-FOLLOWS-DISK** | The live store changes only after its save succeeds. A protection change adopts the new passphrase only after saving under it. | `commands::mutate`, `session::reprotect` |
| **BACKUP-MATCHES-PROTECTION** | After encryption is turned on, changed or turned off, the `.bak` is rewritten under the new protection, so no plaintext copy survives encrypting. | `store::align_backup` via `reprotect` |
| **ONE-EGRESS** | The update check is the only network code. It runs only when the user clicks "Check for updates", or when they have turned on the automatic check. It uses HTTPS only, follows no redirects, reads at most 256 KB, and parses the tag strictly. The automatic check runs at most once every 24 h and stamps the time before fetching, so a failing network can't cause a retry storm. It is off in Microsoft Store and Flatpak builds; the Flatpak build has no network permission; flatpak itself, outside the sandbox, fetches its updates from the repository at terminalis.github.io/packages/flatpak. | `update.rs`, `channel.rs` |

Two more rules support these:

- **Config tolerance.** `config.json` loads forgivingly and keeps keys this build doesn't know, so older and
  newer builds can share it.
- **Import checks.** An import rejects blank and duplicate project names before touching the library, because
  hand-edited store files are supported.

## Testing

- **`cargo test`** covers the core modules. `commands/tests.rs` drives every command the way the webview does:
  arguments are decoded from the webview's JSON, and responses are checked as the JSON it receives. Native
  dialogs are stood in for by calling the staging function each dialog command uses.
- **The clipboard test** is `#[ignore]` because it needs a desktop session. Run it with
  `cargo test -- --ignored copy`; on Linux, `xvfb-run` provides one.
- **`tools/check-contract.sh`** checks that both sides stay wired.
- **The UI itself** can be clicked through in a plain browser against `mock.js`, or in the app with
  `ENVARSO_DEMO=1 npm run dev`.
