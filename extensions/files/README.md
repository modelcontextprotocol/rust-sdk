# File uploads and downloads with rmcp

This example implements upload and download flows from the [Files working group draft](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/blob/0608027f22c8e579823c89d942a158b57cf4916f/specification/draft/file-uploads.md)
for [SEP-3635](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3635).
It follows the [SEP-3371 alignment](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/pull/21)
using MCP 2026-07-28. The draft may change.

The [Files extension](src/) is a library. Two applications use it independently.

- [Fingerprint](examples/fingerprint/handler.rs) reads a local file and reports
  its size and SHA-256. Its [client](examples/fingerprint/main.rs) uploads
  2 MiB of the byte `42`. Change the size to 1024 to use inline data.
- [Export](examples/export/main.rs) returns a CSV from a server-owned path.
  Its client receives a temporary file and checks the exact bytes.

Run either example from the SDK root. Each starts its own loopback HTTP server.

```sh
cargo run --manifest-path extensions/files/Cargo.toml --example fingerprint
cargo run --manifest-path extensions/files/Cargo.toml --example export
cargo test --manifest-path extensions/files/Cargo.toml --all-targets
```

## Accept a file

Declare an `UploadedFile` field and pass its path to the code that processes
the file.

```rust
#[derive(Deserialize, schemars::JsonSchema)]
struct Fingerprint {
    file: UploadedFile,
}

#[tool_router(server_handler)]
impl Tools {
    #[tool]
    async fn fingerprint(
        &self,
        Parameters(input): Parameters<Fingerprint>,
    ) -> Result<CallToolResult, ErrorData> {
        fingerprint_file(input.file.as_path()).await
    }
}
```

[UploadedFile](src/uploaded_file.rs) supplies the `x-mcp-file` schema and
resolves the wire metadata to a verified temporary file when rmcp decodes
the tool parameters. The extension creates the file with a random server-side
name. It never opens a path supplied by a caller. Keep the path within the
handler's lifetime. The extension removes the file on return, error or
cancellation. Copy its contents during the call if they need to persist.

A [second tool](tests/other_tool.rs) takes `document: UploadedFile` and
`needle: u8`. Both the tool name and the file argument name come from the
router. Ordinary tools on the same server pass through unchanged.

## Return a file

The application chooses the source path. The extension reads up to the size
limit and handles HTTP, target expiry and the digest.

```rust
#[tool_router(server_handler)]
impl Reports {
    #[tool(meta = download_only())]
    async fn export_report(&self) -> Result<DownloadableFile, ErrorData> {
        DownloadableFile::from_path(&self.report).await
    }
}
```

For generated data, use `DownloadableFile::new("report.csv", "text/csv", bytes)`.
The [download_only()](src/download.rs) hint is local to this example. It lets
the server hide the tool from clients that lack `download` and reject a direct
call with `-32021` before running the handler. The extension strips the hint
from `tools/list`. The working group is still discussing the download format.

## Register both sides

Both applications use the [same setup](examples/common/mod.rs). Pass the
application's handler to the server and register the extension once.

```rust
let store = Storage::bind().await?;
let mut server = Server::new(handler);
server.register(store.extension())?;

let mut client = Client::new(());
client.register(client_extension(store.address))?;
```

The server uses `ctx.get_tool(&call.params.name).await?` on each `tools/call`.
The generated handler supplies the current schema, including for direct calls
before any listing. The extension filters each `tools/list` page independently.
If tools vary by caller, implement `ServerHandler::get_tool_for_request` with
the same visibility rules as `list_tools` and authorize the call at dispatch.

The host starts a loopback HTTP target and approves its address out of band.
The MCP connection uses newline-delimited JSON over an in-memory stream.
After discovery, the host approves the file and names the argument to fill.
Supply any other arguments on the ordinary tool request.

```rust
let request = CallToolRequestParams::new("fingerprint");
let result = call_with_file(&client, request, "file", "sample.bin", bytes).await?;
```

Wrap a call in `receive_file` to accept one download. The result still carries
the tool's description. Keep the file handle alive while using the path.

```rust
let request = CallToolRequestParams::new("export_report");
let (result, file) = receive_file(client.call_tool(request)).await?;
let file = file.ok_or("Expected a report")?;
let received = tokio::fs::read(file.as_path()).await?;
```

A tool can do both. Wrap `call_with_file(...)` in `receive_file` to send a file
and accept a file in the same call.

## Follow one download

1. The client declares `download: {}`. The server returns a description in
   `content` and a single-use GET target in
   `_meta["io.modelcontextprotocol/files"].downloads`.
2. The [client middleware](src/client.rs) removes the Files metadata before
   returning the result. An ordinary `call_tool` stops here. With
   `receive_file`, the client waits for the entire call to succeed before
   fetching from the approved loopback origin.
3. The [HTTP client](src/transfer.rs) checks expiry, bounds the response and
   verifies the supplied size and digest. It ignores the suggested filename
   when creating the temporary path. Dropping `DownloadedFile` removes the file.
   A failed download never retries the tool.

The [download tests](tests/downloads.rs) exercise opt-in, rejection before
dispatch, corruption, cleanup and simultaneous calls in both directions.

## Follow one upload

1. Both sides declare `io.modelcontextprotocol/files` with `upload: {}`.
   The server advertises `maxInlineBytes: 1024`. The [client](src/client.rs)
   looks for `x-mcp-file` on the tool's `file` argument and checks `maxSize`.
2. The first `tools/call` carries the file ID, name, MIME type, size and digest.
   For a file larger than 1 KiB, the [server layer](src/server.rs) pauses
   dispatch and returns the following result. Values in angle brackets stand
   for per-call secrets or identifiers.

   ```json
   {
     "resultType": "input_required",
     "requestState": "<opaque state>",
     "_meta": {
       "io.modelcontextprotocol/files": {
         "uploads": [{
           "fileId": "<id from file>",
           "url": "http://127.0.0.1:<port>/uploads/<token>",
           "credentials": "omit"
         }]
       }
     }
   }
   ```

3. The client layer checks the target and [uploads the selected bytes](src/transfer.rs)
   using HTTP PUT. Only a 2xx response releases the result to rmcp's multi-round
   request loop. The SDK retries `tools/call` with a fresh request ID, the same
   arguments and the exact `requestState`. There are no `inputRequests` or
   `inputResponses` in this exchange.
4. The server looks up the tool again. If the tool disappeared or its definition
   changed, the server discards the pending upload and returns `-32602` before
   dispatch. Otherwise it checks the arguments, consumes the state once and
   verifies the size and supplied digest. It writes
   the bytes to disk and scopes the temporary file to `next.run(request)`.
   Only the file metadata travels in JSON. The path stays local to the server.

Small files carry base64 `data` in one call. Empty files omit `data` and need no
transfer. The [wire tests](tests/round_trip.rs) exercise both paths and inject
failures, including an HTTP 404, duplicate targets, replay and digest mismatch.

## Scope and safety

- This example compares the entire `Tool` at the two lookups. Even a title
  change invalidates a pending upload. A replacement with identical metadata
  is indistinguishable. The server still controls final dispatch.
- The loopback store serves one principal. Each upload tool has
  one required, top-level file field. Nested and multi-file arguments are
  outside this example. Each result can carry one download. The store buffers
  up to eight pending files per direction, each at most 8 MiB. State and
  targets expire after two minutes. Subsequent admissions reclaim expired slots.
- The host explicitly approves generated bytes and the exact loopback destination.
  The server issues PUT and GET targets. The client also handles raw and multipart POST.
  It rejects redirects, unapproved headers, `path` and `credentials: "include"`.
  The GET client accepts no custom headers. Both directions use `credentials: "omit"`.
- In [multi-round requests](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr),
  `inputRequests` carries additional work a client must fulfill before retrying.
  The Files draft requires the member to be absent on an upload challenge.
  Even `null` is a present member, and the core schema expects an object.
  The SDK decodes both omission and null as `None`. The example's newline
  transport checks presence before that distinction is lost and preserves
  the malformed response as a custom result. Only that call fails. The
  connection stays open and the shared SDK decoder is unchanged.
- Keep payload tracing off. Treat target URLs and request state as secrets.
  A failed transfer may leave staged bytes. If the retry response is lost or
  returns `-32602`, the outcome is unknown. Obtain fresh approval before
  starting a new call.
