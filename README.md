# Issuers

A single-user desktop issue tracker for macOS. It keeps its data in a local
SQLite database that it owns. It is not a client for GitHub or GitLab, and there
is no sync and no second user.

Besides the window, you can drive it from a command line (`issuers-cli`) and
from AI agents over MCP (`issuers-mcp`). Both talk to the running app through a
local HTTP API, so the app stays the only thing that writes to the database.

Built in Rust with [GPUI](https://github.com/zed-industries/zed), the UI
framework behind the Zed editor, and the
[gpui-component](https://github.com/longbridge/gpui-component) widget library.

## Features

- **Issues** with a title, body, Status, Priority and an optional Size.
- **Status**: `Todo`, `Doing`, `Blocked`, `Done`, `Cancelled`.
  **Priority**: `None`, `Low`, `Medium`, `High`, `Urgent`.
- **Views**: one predefined list per Status, plus All, in the sidebar.
- **Tags**: free-form and case-insensitive (`Bug` is `bug`). A Tag exists only
  while some Issue carries it. Filtering by a Tag narrows whichever View is
  active.
- **Sub-issues**, exactly one level deep. A Parent cannot be marked Done while
  any of its Sub-issues is still open. Done and Cancelled both count as
  settled.
- **Size**: a relative whole number from 0 to 255, with whatever unit you
  choose. A Parent shows a **Total size**: its own Size plus its Sub-issues'.
  So a Parent's own Size should be the work its parts don't cover.
- **Per-repository trackers**: a repository can carry its own set of issues,
  committed with the code, with readable diffs. Each opens in its own window.
- **Cancel vs delete**: cancelling records that you decided not to do
  something. Deleting removes something that should never have existed.
- Saves edits automatically, follows the system's light/dark appearance, and
  ships 21 themes. Light and dark themes are chosen separately.
- Remembers what you were looking at (View, Tag filter, search, selection)
  between launches.

See [`CONTEXT.md`](CONTEXT.md) for the full vocabulary, including what is
deliberately left out: assignees, comments, projects and deeper nesting.

## Requirements

- macOS
- A recent stable Rust toolchain (the crate uses edition 2024)
- Xcode with the Metal Toolchain, which GPUI needs to compile its shaders:

  ```sh
  xcodebuild -downloadComponent MetalToolchain
  ```

  Without it, a clean build fails with "missing Metal Toolchain".

## Install

```sh
./scripts/install.sh
```

This installs three binaries to `~/.local/bin`:

| Binary        | What it is                                                     |
|---------------|----------------------------------------------------------------|
| `Issuers`     | The desktop app. It also hosts the local API.                  |
| `issuers-cli` | The command-line client.                                       |
| `issuers-mcp` | The MCP server for AI agents.                                  |

It also bundles the app as `~/Applications/Issuers.app`, so you can open it from
Finder, Launchpad or Spotlight. The binary lives in the bundle, and
`~/.local/bin/Issuers` is a symlink to it. Its icon is `assets/AppIcon.icns`,
drawn by `swift scripts/make-icon.swift`.

Install and update with the script, not a bare `cargo install`. Cargo knows
nothing about the bundle, so it would write a second, separate copy of the app
over the symlink. Running the script again puts things right.

Make sure `~/.local/bin` is on your `PATH`. The script stops with an error if a
binary isn't on `PATH`, or if an older copy elsewhere on `PATH` would run
instead.

To uninstall, run `./scripts/uninstall.sh`. It runs `cargo uninstall` and then
deletes `~/Applications/Issuers.app`; `cargo uninstall` on its own would leave
the app behind. Your issues in `~/.config/issuers/` are kept.

## Using the app

```sh
open ~/Applications/Issuers.app   # or from Finder, Launchpad or Spotlight
Issuers                           # from a terminal
cargo run                         # from the repository
```

Closing the window does not quit the app, as usual on macOS. Click the Dock icon
to reopen it, or press `cmd-q` to quit.

### Keyboard

These work while the issue list has focus:

| Key            | Action                        |
|----------------|-------------------------------|
| `j` / `↓`      | Next issue                    |
| `k` / `↑`      | Previous issue                |
| `c`            | New issue                     |
| `e`            | Edit the selected issue       |
| `x`            | Delete the selected issue     |
| `/`            | Filter by title               |
| `t`            | Tags                          |
| `s`            | Sub-issues                    |
| `z`            | Size                          |

These work anywhere, including while typing in a field:

| Key            | Action                        |
|----------------|-------------------------------|
| `escape`       | Stop editing                  |
| `cmd-n`        | New issue                     |
| `cmd-b`        | Show or hide the sidebar      |
| `cmd-w`        | Close the window              |
| `cmd-q`        | Quit                          |

## Command line

The app must be running. `issuers-cli` sends its requests to the app rather than
opening the database itself.

```sh
issuers-cli list --status Doing --tag ui
issuers-cli show 12
issuers-cli new "Fix the sidebar flicker" --priority High --tag ui --size 3
issuers-cli set 12 --status Done
issuers-cli set 12 --size none            # clear the Size
issuers-cli tag add 12 bug
issuers-cli sub add 4 12 13               # make 12 and 13 sub-issues of 4
git log -1 --format=%B | issuers-cli new "Follow up" --body -
issuers-cli list --json                   # the API's JSON instead of a table
```

Three commands are about a tracker rather than its issues, and work with the
app closed. Run them from a repository's root:

```sh
issuers-cli init    # give this repository its own tracker, to commit
issuers-cli open    # open Issuers on it, in an instance of its own
issuers-cli dump .issuers/issues.db    # the file as text
```

`init` also sets git up to show readable diffs of the tracker, through `dump`.
Git keeps that setting per clone, so run `init` again after cloning a
repository that has a tracker. Two branches that both changed the tracker
conflict as whole files: keep one side.

Run `issuers-cli --help` for every option. Status and priority names are
case-insensitive. You can only change an existing Issue's Tags with
`issuers-cli tag add|rm`, not with `set`.

Exit codes:

| Code | Meaning                                         |
|------|-------------------------------------------------|
| `0`  | Success                                         |
| `1`  | The request was refused or failed               |
| `2`  | Bad command line                                |
| `3`  | The app isn't running                           |

Errors always go to stderr, so with `--json` stdout is either valid JSON or
empty.

## AI agents (MCP)

`issuers-mcp` is a stdio MCP server. Add it to your client's configuration. This
repository's own [`.mcp.json`](.mcp.json) is an example:

```json
{
  "mcpServers": {
    "issuers": { "command": "issuers-mcp", "args": [] }
  }
}
```

It provides nine tools: `list_issues`, `get_issue`, `create_issue`,
`update_issue`, `add_tag`, `remove_tag`, `list_tags`, `add_sub_issue` and
`remove_sub_issue`. On connection it also sends the tracker's rules to the
agent. There is deliberately no delete tool: an agent can cancel an Issue, but
deleting one is left to you.

The app must be running. If it isn't, every tool reports that. Running
`issuers-mcp` by hand in a terminal looks like a hang: it is waiting for a
client on stdin.

## HTTP API

While the app runs, it serves a small JSON API on `127.0.0.1`. The port and a
bearer token are written to an address file readable only by you (see
[Where the data lives](#where-the-data-lives) for where). The token changes on
every launch, so read the file each time rather than saving the token. For the
global tracker:

```sh
f=~/.config/issuers/api.json
port=$(jq -r .port "$f"); token=$(jq -r .token "$f")
curl -s -H "Authorization: Bearer $token" "http://127.0.0.1:$port/issues?status=Doing"
```

| Method                | Path                                   |
|-----------------------|----------------------------------------|
| `GET`, `POST`         | `/issues`                              |
| `GET`, `PATCH`, `DELETE` | `/issues/{id}`                      |
| `PUT`, `DELETE`       | `/issues/{id}/tags/{name}`             |
| `PUT`, `DELETE`       | `/issues/{parent}/sub-issues/{child}`  |
| `GET`                 | `/tags`                                |

The full specification, including statuses and fields, is in
[`docs/openapi.yaml`](docs/openapi.yaml). The API answers `404` for something
that doesn't exist and `409`, with an explanation, for a change the rules
refuse.

## Where the data lives

The app, the CLI and the MCP server each pick a database the same way, first
match wins:

1. `ISSUERS_DB`, if set: that file. Use it for a scratch database while
   developing: `ISSUERS_DB=/tmp/scratch.db cargo run`.
2. A `.issuers/` directory **in the current directory** (not its parents):
   that repository's own tracker, `.issuers/issues.db`, which can be committed
   with the code. Run things from the repository's root.
3. Otherwise your global tracker, in `~/.config/issuers/` (or
   `$XDG_CONFIG_HOME/issuers` if that is set to an absolute path). Opening the
   app from Finder, the Dock or Spotlight always lands here, and the CLI says
   so on stderr when it does.

The global directory holds:

- `issues.db`: the global tracker, holding Issues and Tags
- `state.db`: your themes and sidebar setting, and where you were in each
  tracker
- `api.json`: the API's port and token while the app runs on the global tracker
- `run/<hash>.json`: the same for any other database, named after its path, so
  a token is never written into a repository

For a repository's tracker, run `issuers-cli init` once and then
`issuers-cli open`, both from the repository's root. Running `Issuers` there
works too, but ties up the terminal. The window's title names the repository.
[`docs/adr/0014`](docs/adr/0014-a-repository-can-carry-its-own-tracker.md)
explains the design and its limits.

On first launch, the app moves data from an older install under
`~/Library/Application Support/` to the new location. The older
`ISSUE_TRACKER_DB` variable still works too.
[`docs/adr/0012`](docs/adr/0012-the-rename-to-issuers-carries-old-installs-across.md)
and [`0013`](docs/adr/0013-the-data-directory-is-under-dot-config.md) explain
how and why.

## Development

```sh
cargo build
cargo test                       # one test: cargo test <name>
cargo fmt
cargo clippy
cargo run --bin issuers-cli -- list
cargo run -p issuers-mcp
```

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`,
`cargo clippy -D warnings` and `cargo test --workspace`, all with `--locked`.
Commit `Cargo.lock` with any `Cargo.toml` change.

### Layout

```
src/
  domain/      pure types and rules (no GPUI, no SQLite)
  store/       SQLite persistence and migrations
  projection.rs  the in-memory copy of all Issues; every change goes through it
  api/         HTTP routing, auth and wire types (no GPUI)
  operations.rs, client.rs   build and send API requests (shared by CLI and MCP)
  cli/         issuers-cli
  ui/          the GPUI app: views, themes, menus, the API server thread
crates/issuers-mcp/   the MCP server, a separate workspace member
assets/themes/        the bundled themes
docs/adr/             architecture decision records
docs/openapi.yaml     the API specification
```

Everything except `ui/` is a library crate (`issuers`), so the core logic
cannot depend on GPUI and is tested without a window.
[`CLAUDE.md`](CLAUDE.md) covers the architecture in depth, and `docs/adr/`
records why each decision was made.

## Licence

GPL-3.0-only. See [`COPYING`](COPYING). The exception is `.agents/skills/`,
which is vendored from `mattpocock/skills` and stays MIT under its own
`LICENSE`.
