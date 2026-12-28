# Language servers

How the harness runs the user's language servers and tells the model what they find wrong after an edit (`src/lsp/`, the end of `run_tools` in `src/agent.rs`, the prompt and the turn in `src/main.rs`). It follows Claude Code, the project's target ([thegraph](../agents/thegraph.md)). "Measured" below is Claude Code 2.1.358 on Windows, `-p --model claude-haiku-5-5`, against a scripted fake API and a scripted fake language server (2026-12-28), unless it says otherwise. Navigation (definitions, references) is not built: maintainer's call (2026-12-28), diagnostics first, shown against navigation first, both at once, and waiting for MCP (#10).

## Which servers

`lspServers` in `~/.just-harness/settings.json` maps a name to a config with Claude Code's field names (its plugins manifest reference, read raw on 2026-12-28). Maintainer's call (2026-12-28), shown against a plugin system first and against starting known servers found on `PATH`. For Rust:

```json
{
  "lspServers": {
    "rust-analyzer": {
      "command": "rust-analyzer",
      "extensionToLanguage": { ".rs": "rust" }
    }
  }
}
```

- Supported: `command`, `args`, `extensionToLanguage`, `env`, `initializationOptions`. Any other field stops the REPL at start with its name, Claude Code's other nine (`transport`, `settings`, `workspaceFolder`, the three timeouts, `restartOnCrash`, `maxRestarts`, `diagnostics`) included: nothing is accepted and ignored (maintainer's call, 2026-12-28).
- Two servers for one extension are an error here. Claude Code lets the first registered win and warns; the order of a JSON object's keys is not kept by `serde_json` as this crate builds it, so "first" could not be told.
- An extension is one dot and a name, compared without case. `.d.ts` is refused, since only the part after the last dot is looked up and it would never match.
- There is no wait limit for `initialize`, as in Claude Code when `startupTimeout` is unset: edits go on meanwhile, and the server gets the last text of each file once it is ready.

## The question before a server starts

rust-analyzer's security page (raw, master, read 2026-12-28) says it "assumes that all code is trusted", and that build scripts and proc macros run by default. So starting a server in a repository can run that repository's code, which until then took an approved `shell` call. The first time a written file has a server, the user is asked once whether language servers may start in this repository. Yes and no are both saved, and hold for every server of the settings. Maintainer's call (2026-12-28), shown against starting without asking and against letting a repository name a server.

- The answers are in `~/.just-harness/language-servers.json`, one object of repository path to `true` or `false`; deleting a line asks again. A repository's own files are never read for it. A file that cannot be read starts nothing and is left as it is. The path is written whole, not as the `-` folder name memory uses, because `/a/b` and `/a-b` share that name and would share an answer.
- The repository is `consent_root` in `src/memory.rs`: the folder of the nearest `.git`, or the main repository when that lists the folder as its worktree (`.git/worktrees/*/gitdir`). A `.git` file can name any repository or folder, and a `.git` link can lead to another's file, so an unpacked archive could otherwise take the yes given elsewhere. A submodule and a worktree of a bare repository are asked for by themselves.
- The question comes after the edit is done and shown, in the turn. With no answer (Ctrl-C, end of input) nothing is saved and the next edit asks again. `AllowAll` does not answer it, so a program that approves every call does not save a yes in the user's name.
- The server inherits the environment, an API key given there included, as `shell`'s commands do.

## What the model gets

A text block of its own after the results of the next request, or after the user's line when the turn had ended: `<new-diagnostics>`, with Claude Code's wording, marks (`✘` error, `⚠` warning, `ℹ` information, `★` hint) and absolute paths, lines and columns from 1. Claude Code puts it in a `system` entry, which this harness does not send.

- **An edit does not wait** (measured: the request with the edit's result left before the server had started).
- **After each edit of a file, everything still wrong in it comes again,** what did not change included, with the new lines (measured). Nothing is sent of what the server said before it was told of the edit; it waits for the server to publish, and a server that publishes only when its diagnostics changed brings nothing for an error left as it was (measured the same in Claude Code). The same diagnostic published again with no edit in between is not repeated (measured).
- **Files the model did not edit** come too when the server publishes about them, marked `(elsewhere)` and with a longer heading, once each (measured).
- **Limits:** the 10 most severe for a file, and 30 in one entry (measured). Files the model edited go first, and one that does not fit whole goes with the next request. Claude Code cuts the file at 30 and loses what is past it, whichever file it is: with twelve files of 12 warnings and an error in the edited file, the error never came.
- **Files the model did not edit take the room left,** at most 30 for each edit over all the requests after it, those holding errors before those with warnings only. What does not fit goes when the server says it again after a later edit, as Claude Code did in the same measurement: its next edit brought the next 30. Maintainer's call (2026-12-28), shown against sending the rest over the following requests, whose cost grows with the repository's warnings, and against never sending these files, which hides what an edit breaks elsewhere.
- **One message** is cut at 500 characters (`MAX_MESSAGE_CHARS`). Claude Code has no such limit but cuts the whole entry at 4,000 characters, so one long message hides the rest (measured with a message of 30,000). At 500, a full entry of 30 is about 17,000 characters. A judgement, not a measurement.
- **A diagnostic about an earlier version** of the file, where the server gives a version, is dropped (measured).
- **A dropped turn** (Ctrl-C, API error) gives its diagnostics back: `turn_kept` and `turn_dropped` settle what `take_diagnostics` handed out, since a sent request can still be dropped from the history.
- A file changed by `shell` tells the server nothing (measured), so after a `cargo fmt` the lines can be off until the next edit.
- An error that came `(elsewhere)`, went away and came back is not sent again until the model edits that file, because servers clear and publish again on each check and it would otherwise repeat after every edit.
- The text stays in the history until a compaction; clearing empties only tool results ([tool-result-clearing](tool-result-clearing.md)).

## The server process

- One per name, started at the first write of a file it serves, with the working folder as its folder and root. `didOpen` then `didSave` at a file's first write, `didChange` with the whole text then `didSave` after (measured).
- **Its own process group,** so a Ctrl-C that cancels a request does not reach it, and a task outside the turn, so dropping the turn does not end it.
- **Requests from the server** are answered, since it may wait: `null` for each item of `workspace/configuration`, `null` for registrations, "method not found" for the rest, `workspace/applyEdit` included, so a server cannot change files through the harness.
- **It stopped by itself** when its output closes, it writes something other than protocol messages, or a header passes 64 KiB or a body 32 MiB (Claude Code's limits, from its components page). It starts again at the next edit, or at once when an edit is waiting, three times in a run at most (maintainer's call, 2026-12-28). Claude Code's docs give three as the default too, but it started one seven more times when each edit crashed it (measured); how it counts was not found. A program that cannot be started is tried again at the next edit of a file it serves, as Claude Code's code-intelligence page says it does; the files written meanwhile are not sent to it. The REPL prints each of these before the next prompt and at the end.
- **The end:** `shutdown` and `exit`, then the group is killed after 2 seconds (`SHUTDOWN_WAIT`) in all. Claude Code's default is 60 seconds; the maintainer asked that the exit not be held for long, and 2 is a judgement.

## With rust-analyzer

Measured in WSL with rust-analyzer 1.100.1, scratch crates, the harness's REPL and a scripted fake API (2026-12-28):

- A type error put in by `edit_file` came with a later request, message, code and line right; after another edit that left it in place, it came again.
- **The first check is slow to start:** `cargo check` began 6 to 36 seconds after the server did (its own log, six runs, the longest with other work on the machine), and a rustc error can come only after it. In two of ten runs an error that was fixed 35 to 38 seconds in never came. After the first check, an edit's errors were published in 0.1 to 0.5 seconds.
- **A fixed error was not reported again** in four tries: a plain check, and a check slowed by 3 seconds with the fix made after it, just after it and during it, polled every 0.3 to 0.5 seconds. It can happen by its source (it merges older `cargo check` results and stamps them with the current version), so the version check above does not rule it out.
- In a crate with 90 warnings in 45 other files, one edit brought 30 of them, about 3,000 characters, and no more in the six requests after. Before the limit for each edit was built, it brought all 90 over three requests.
- `cargo check` from `shell` a second after an edit waited for rust-analyzer's own check to release the build folder ("Blocking waiting for file lock"): 6.2 s in all with a build script of 8 s. With `"initializationOptions": { "cargo": { "targetDir": true } }` it did not wait, but ran the build itself: 7.6 s.
- The REPL ended 0.2 to 1.8 s after its input, with no rust-analyzer process left.

`examples/fake_lsp.py` stands in for a server in the tests and by hand; its docstring says what it reacts to.
