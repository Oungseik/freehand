# ChatGPT plan and Responses WebSocket

[OpenAI's plan constraints](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)
limit continuation to the authenticated socket. [WebSocket mode](https://developers.openai.com/api/docs/guides/websocket-mode)
uses response.create and a previous response ID. With storage disabled, an evicted
response ID cannot be recovered from a server archive.

The session owns its transcript. The connection remembers the ID of the latest
completed response, its settings and a SHA-256 digest of the input and output items.
The digest excludes results generated locally after that response. This lets a Bash
result be the first item in the next incremental request. An edit or summary
invalidates the local baseline. An authorization change or cancellation discards
the connection. An evicted response ID triggers one full submission without that ID.

The prefix digest uses local content-addressed image references. Only items selected
for transmission have their images read, verified and expanded. If verification fails,
the model sees a text notice instead and that reply cannot anchor a continuation.

A lost socket discards its prefix and any in-progress reply, including proposed tool
calls. A new socket gets the current input once. Its first completed response gives
the next request a new continuation ID. Failed connection attempts do not serialize
or trace the transcript. Only network failures opening the connection can retry
indefinitely; repeated interruptions after opening it are bounded. Cancellation drops
the pending operation, including any retry wait.

The [CLI tests](../../tests/cli.rs) compare the WebSocket frames with recorded trace
requests and ensure recovery does not rerun a completed command. The [OAuth smoke
tests](../../tests/smoke.rs) check browser sign-in, model discovery and a WebSocket
upgrade against a loopback issuer with short-lived signed test credentials.
