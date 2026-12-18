# Provider compatibility notes

The reference is Microsoft FreeHand at f0e2395f46d07c3b55b51c285fd200db9df9979c.
These notes describe the reference behavior and the main compatibility checks.

* The editable transcript contains `{"items": [...]}` in the selected provider's wire format.
  A valid edit replaces the saved prefix. The running turn's new items are appended after the
  replacement. A malformed edit leaves the old transcript usable.
  [agent.py, save_transcript and load_transcript_if_edited](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/agent.py#L1016-L1071)
* Use an explicitly named key, then its saved equivalent under `auth.json`'s `api_keys`.
  Only the provider's own base URL gets an implicit key. Chat Completions requires a base URL.
  Never forward credentials on an untrusted redirect.
  [providers.py, key_env and api_key](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/providers.py#L1930-L1952)
  [auth.py, Store](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/auth.py#L131-L219)
* Responses uses `/responses`, an `instructions` string, and the transcript as `input`. Send
  `store=false`, omit server-generated item IDs, keep `call_id`, and retain encrypted reasoning.
  Match a `function_call` with `function_call_output`. Assemble the final output from ordered
  `response.output_item.done` events or the terminal response. A disconnected stream without a
  completed or incomplete response is an error.
  [providers.py, Responses](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/providers.py#L80-L359)
* Chat Completions uses `/chat/completions`, prepends a system message and wraps each tool schema
  under `function`. Accumulate streamed tool fields by index and retain vendor metadata. Usage can
  arrive after the finish reason in a chunk with no choices. Each result has role `tool` and a
  `tool_call_id`. Endpoints can send a JSON reply even when streaming was requested.
  [providers.py, Chat](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/providers.py#L869-L1172)
* Messages uses `system`, `messages`, and `input_schema`. Assemble `input_json_delta` fragments
  before interpreting a `tool_use` block. Keep signatures beside thinking blocks, join consecutive
  tool results in one user message, and add cache reads and writes to the input count.
  [providers.py, Anthropic](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/providers.py#L1240-L1627)
  [Offline stream examples](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/tests/fake_providers.py#L111-L187)

An asynchronous [reqwest client](https://docs.rs/reqwest/latest/reqwest/struct.ClientBuilder.html)
supports JSON requests, per-read timeouts and disabling redirects. A network
[chunk](https://docs.rs/reqwest/latest/reqwest/struct.Response.html#method.chunk) may split a UTF-8
character or contain several events. Decode complete lines before parsing SSE records. No command
should execute from an interrupted reply.

## Sign-in and verification

[FreeHand's OAuth flow](https://github.com/microsoft/FreeHand/blob/f0e2395f46d07c3b55b51c285fd200db9df9979c/src/freehand/runtime/auth.py#L219-L440)
uses a loopback callback, state, PKCE and a nonce. The ID token comes from the token endpoint
over TLS. Validate the issuer, audience, expiry, nonce and subject. Reuse an issued client ID for
later sign-ins. Keep refreshes under an exclusive file lock and re-read the current credential
after acquiring it because another process may already have rotated the token.

The Rust client restricts ChatGPT plan credentials to the official Responses endpoint, including
when `auth` is set explicitly. A test may override `FREEHAND_AUTH_BASE` with an HTTP server on
`127.0.0.1`. Refresh and revocation check the account issuer before sending its refresh token.
Redirects are disabled, and the revocation URL must share the issuer's origin.

The following checks use temporary homes and loopback servers. For the last command, use a
Python environment with the reference checkout's CLI dependencies. Its Anthropic comparison
requires the compatible SDK listed in the reference `pyproject.toml`.

```sh
cargo test -p freehand-providers
cargo test -p freehand-core auth::
cargo build -p freehand
python3 rust/oauth-smoke.py target/debug/freehand
python3 -B rust/providers-smoke.py /path/to/FreeHand target/debug/freehand
```

The provider smoke test compares stdout and exit status for one successful Bash exchange per
protocol, and checks for the result in the next request. These tests do not contact a live
model service or establish compatibility with every gateway.
