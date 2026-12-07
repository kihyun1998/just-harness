# Measuring without paid calls

Claude Code's behaviour is the target (`docs/agents/thegraph.md`), and its docs do not cover everything: #17 found that every resume re-reads the instruction files, where the docs describe only `/cd`. The installed `claude` can be measured for free by pointing it at a local fake API. The same fake API drives this harness's REPL, by hand and in `tests/repl.rs` (#18).

## Rules

- Never run a measurement against the real API by accident: set `ANTHROPIC_BASE_URL` on the same command.
- Never use the default Claude Code config folder or this harness's real home. A measurement gets a scratch `CLAUDE_CONFIG_DIR` and `HOME`.
- A live call costs money, so the maintainer approves it first, with an amount. The key in `.env` got `401 invalid x-api-key` on 2026-11-05 and has to be replaced before any live call or new fixture recording.
- Say which it was when writing a result down: measured here, reported by a review pass, or read from the docs. Only `-p` mode was measured directly so far.

## The fake API

`examples/fake_api.py` logs every request and answers by the last user line. Its docstring lists the words it reacts to, and says how it serves requests and what it prints once listening. It needs Python 3.7 or later, for `ThreadingHTTPServer`. The flags are `--port` (18765 by default), `--log`, `--limit` (refuse past that many bytes of messages, as "prompt is too long"), `--report-tokens`, `--refuse-block <message>` (a 400 for any request holding an image or document block) and `--refuse-summary-with-results`.

```sh
python3 examples/fake_api.py --port 18765 --log /tmp/x/requests.jsonl --limit 30000 &
```

Each log line is `{"path", "size", "over", "body"}`, so the request is there to compare.

## Measuring Claude Code

```sh
CLAUDE_CONFIG_DIR=/tmp/x/config \
ANTHROPIC_API_KEY=sk-ant-fake \
ANTHROPIC_BASE_URL=http://127.0.0.1:18765 \
CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
claude -p --session-id <uuid> "first line" </dev/null

claude -p --resume <uuid> "second line" </dev/null    # same variables, from any folder
```

Read `messages` and `system` in the log. To measure the home folder's own files, set `HOME` to a scratch folder and unset `CLAUDE_CONFIG_DIR`. For worktrees, `git worktree add --orphan -b <name> <path>` needs no commit in the scratch repository.

## Driving this harness

```sh
cd /tmp/x/project
(echo "read a.txt"; sleep 1; echo "second line"; sleep 1) |
  HOME=/tmp/x/home ANTHROPIC_API_KEY=x ANTHROPIC_BASE_URL=http://127.0.0.1:18765 \
  /path/to/target/debug/just-harness
```

`tests/repl.rs` does the same from `cargo test`: it starts the fake API on port 0 and the built binary with `HOME` and the working folder in a scratch folder, and waits for the `> ` prompt and `allow? ` instead of sleeping. It needs `python3`, and fails saying so where it is missing.

## On Windows

The crate builds only on Unix. Build and test in WSL against the Windows checkout, with the build output in WSL's own filesystem:

```sh
wsl.exe -d Ubuntu -- bash -lc '. ~/.cargo/env; cd /mnt/c/<checkout> && CARGO_TARGET_DIR=$HOME/<dir> cargo test'
```

- From Git Bash, set `MSYS_NO_PATHCONV=1` for a `wsl.exe` command that carries a `/mnt/...` path as an argument; without it the path is rewritten to a Windows one.
- A build whose target folder is under `/mnt/c` is slow: review copies built there took up to 33 minutes on 2026-12-02.
- `/mnt/c` ignores case and keeps 8.3 short names, so a test that depends on either behaves differently there and under `/tmp`.
- A checkout from before #29's fix kills every process of the WSL user when a shell-timeout test runs.
- `wsl.exe ... -- <command>` hands the command to the distribution's default shell as one line, so `$VAR` and `$(...)` are expanded there before `bash -lc` runs: `wsl.exe -d Ubuntu -- bash -c 'cd /; echo $PWD'` printed the checkout's `/mnt/c` path on 2026-12-07, and a `CARGO_TARGET_DIR=$PWD/target` build landed in the Windows checkout. `wsl.exe --exec` printed `/`. Use `--exec`, or a script file, for a command that relies on its own expansion.

## Traps met

- **Lines typed ahead are dropped.** The approval prompt discards what arrived before it (`docs/map/agent-loop.md`), and the first start can take seconds on a slow disk. Driving by hand, pause about 4 seconds before an answer such as `y`; a program can wait for `allow? ` instead, which is printed after the drop.
- **zsh does not split `$FLAGS`.** `"$BIN" $FLAGS` with `--resume <path>` passes one argument and fails with the usage line.
- **`timeout` is not on macOS.** `timeout 110 cargo build 2>&1 | grep ...` prints nothing and looks like a clean build.
- **Mutation runs rebuild the binary.** `cargo test` builds `target/debug/just-harness` too, so do not drive the REPL while a mutation is applied.
- **A mutation can build nothing.** A copy refreshed with `rsync -a` puts back the source's older mtime over a mutated file, and a `sed` then `touch` in the same second as the last build was not rebuilt either (cause not confirmed; with `sleep 1` before `touch` it was): cargo printed `Finished` with no `Compiling`, and the mutation read as survived on the stale binary (#18's runs). Count a `src/` mutation only where the run printed `Compiling just-harness`. The same holds the other way: a mutation copy and the checkout built into one `CARGO_TARGET_DIR` share their artifacts, so the checkout's next `cargo test` ran the last mutation's binary without rebuilding and failed on it (#25's follow-up, 2026-12-07). Give the copy its own target folder.
- **A pipe hides a failure.** Run the checks bare at the end: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- **A checker that cannot name a folder may block a command.** A hook on `git` commands refused `git -C <path>` and `cd` into a scratch folder in one command. Keep such setup in a script file.
