# A repository can carry its own tracker

A Tracker is one database of Issues. Besides the global one, a repository can
hold its own at `.issuers/issues.db`, committed alongside the code, so that the
Issues about some code are versioned, branched and cloned with it. The app, the
CLI and the MCP server all work on whichever Tracker they find, by one rule:

1. `ISSUERS_DB`, when set.
2. `.issuers/` in the current directory.
3. The global Tracker, in `~/.config/issuers/`.

It is called a Tracker, not a project. `CONTEXT.md` rules out Project as a kind
of record above an Issue, and this is not one: it is a whole separate set of
Issues, with nothing relating one set to another.

## Considered options

**Searching parent directories, as git does.** Rejected: only the current
directory is looked in, on the assumption that it is the repository's root.
The cost is that running from a subdirectory falls back to the global Tracker,
which could file an Issue in the wrong place. So the fallback is announced, on
stderr by the CLI and in its `initialize` instructions by the MCP server.

**Committing a text export instead of the database.** It would merge line by
line. Rejected because it is a second copy that can disagree with the first,
and needs an import with rules for every conflict. The binary file is committed
as it is, and `issuers-cli dump` is git's `textconv` driver, so diffs are
readable even though merges are not.

**Several Trackers in one window.** Rejected in favour of one instance of the
app for each. The projection, the API and its token all belong to a process
(`docs/adr/0005`), and a second instance needs none of them to change.

**A file watcher, to notice git replacing the file.** Rejected; see
`docs/adr/0002` for what is done instead.

## Consequences

Two branches that both changed the Tracker conflict as whole files, and
resolving that means keeping one side and losing the other's changes. Issue ids
are per branch too: #12 filed on each of two branches is two different Issues.
This suits one person moving between branches, not a team filing in parallel.

A committed file must hold only what the repository should share. Preferences
and Working state therefore moved to `~/.config/issuers/state.db`
(`docs/adr/0003`), and the API's address and token to `~/.config/issuers/run/`
(`docs/adr/0006`).

Opening a Tracker with a newer build migrates the file, which git then shows as
a change. An older build refuses the migrated one, and says to update.

The `git config` that enables readable diffs is per clone, because git will not
take a command to run from a repository. `issuers-cli init` sets it, and has to
be run once in every clone.
