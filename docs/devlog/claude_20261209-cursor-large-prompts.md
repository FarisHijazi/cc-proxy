# Cursor large prompts came back as empty turns

## Symptom

Claude Code sessions on `cursor-composer-fast` stopped early. Each Cursor reply was a successful `end_turn` with no
content and 0 output tokens. A headless `claude -p` turn reproduced it once the prompt passed roughly 400 KB.
Prompts of 4, 200 and 300 KB returned a Bash `tool_use` and the right answer.

## What Cursor sends

Captured on 2026-12-09 with a throwaway build on the inference host, replaying the body Claude Code sends (517 KB of
rendered prompt; HTTP 200, no trailers):

| frame | field | content |
| --- | --- | --- |
| 1 | `interaction_update.13` | empty |
| 2 | `exec_server_message.10` | request context id |
| 3 to 6 | `kv_server_message.set_blob_args`, ids 0 to 3 | system prompt, user info, state, the 517 KB prompt |

These four kv frames arrive about 1.6 s in. For a 16 KB prompt the model's thinking follows about 0.4 s later. For
the 517 KB prompt nothing followed within 5 s. Every reply, small or large, ends on silence: Cursor never sends an
END frame. The field map comes from `cursor-agent` 2026.10.22's bundled schema (`KvServerMessage`, `SetBlobArgs`).

## Mechanism

`run_agent` started its 5 s end-of-turn window on any data, so the kv frames started it. On a large prompt Cursor
takes longer than 5 s to start answering, the read ended first, the decoder found no model output, and the framer
emitted an empty `end_turn`. Not a size limit: with the fix, the 517 KB prompt answered in 18 s and one with the
padding doubled (a 1,085 KB request body) in 19 s, both with the expected Bash `tool_use`.

A first diagnostic run raised the window to 240 s for every frame. It came back as a 502 after 236 s, and the old
error path dropped both the body and the read error's text. Inferred, not observed: the reply arrived within about
18 s as it did with the fix, then the read kept waiting for an END that never comes until the stream broke. Either
way, a long window after the model has spoken only delays the turn, so it stays 5 s.

## Fix

Only model output (text, thinking, tool call, turn end) opens the 5 s window. Before that the client waits up to
60 s. A stream with no model output and no END frame is now a 502 naming the prompt size, never an empty `end_turn`.
Cursor errors with no detail now carry their own message instead of a bare `Upstream error`.
