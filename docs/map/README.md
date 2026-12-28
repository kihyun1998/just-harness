# Territory map

The territory map. A measured value, an outside constraint and the reason behind a design judgement go to a note here.
Notes are added as they come up, or all at once with `grill-map`, which also reads hand-written notes as leads and keeps their paths.

## Notes

- [Talking to the Messages API](messages-api-stream.md): `src/api/`, from request to assembled message.
- [The agent loop and its tools](agent-loop.md): `src/agent.rs`, `src/tools/`, `src/main.rs`.
- [Sessions on disk](sessions.md): `src/session.rs`, the REPL's `--continue` and `--resume`.
- [Prompt cache](prompt-cache.md): the request shape that makes the cache hit, and the per-turn report.
- [Clearing old tool results](tool-result-clearing.md): `src/clearing.rs`, the REPL's turn start, and the thinking it has to remove.
- [Compaction](compaction.md): `src/compaction.rs`, the summary request and the history that continues from it.
- [Language servers](language-servers.md): `src/lsp/`, the question before a server starts, and the diagnostics after an edit.
- [Project memory](memory.md): `src/memory.rs`, the instruction files and the model's memory folder, carried in one message.
