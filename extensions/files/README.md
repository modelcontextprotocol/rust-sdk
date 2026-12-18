# File uploads and downloads with rmcp

This example implements upload and download flows from the [Files working group draft](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/blob/0608027f22c8e579823c89d942a158b57cf4916f/specification/draft/file-uploads.md)
for [SEP-3635](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3635).
It follows the [SEP-3371 alignment](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/pull/21)
using MCP 2026-07-28. The draft may change.

Run the example from the SDK root.

```sh
cargo run --manifest-path extensions/files/Cargo.toml --example files
cargo test --manifest-path extensions/files/Cargo.toml --all-targets
```

The [host](examples/files/main.rs) registers the [Files extension](src/) once
on each side of one MCP connection, then calls two tools on the same server.

1. `fingerprint` accepts a 2 MiB upload and reports its size and SHA-256.
   Change the sample size to 1024 to try the inline path.
2. `export_report` returns a CSV. The host opts into a download for this call
   and checks the bytes of the temporary file.

## Define both tools

The [application](examples/files/handler.rs) uses a single rmcp tool router.
An `UploadedFile` argument supplies a local path. A `DownloadableFile` return
value supplies a name, MIME type and bytes.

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

    #[tool(meta = download_only())]
    async fn export_report(&self) -> Result<DownloadableFile, ErrorData> {
        DownloadableFile::new("report.csv", "text/csv", Bytes::from_static(REPORT))
    }
}
```

[UploadedFile](src/uploaded_file.rs) supplies the `x-mcp-file` schema and
resolves the wire metadata to a verified temporary file when rmcp decodes
the tool parameters. The extension creates the file with a random server-side
name. It never opens a path supplied by a caller. Keep the path within the
handler's lifetime. The extension removes the file on return, error or
cancellation. Copy its contents during the call if they need to persist.

A [different upload tool](tests/other_tool.rs) takes `document: UploadedFile` and
`needle: u8`. Both the tool name and the file argument name come from the
router. Ordinary tools on the same server pass through unchanged.

For a file already on disk, use `DownloadableFile::from_path(&path).await`
with a path chosen by the application.
The [download_only()](src/download.rs) hint is local to this example. It lets
the server hide the tool from clients that lack `download` and reject a direct
call with `-32021` before running the handler. The extension strips the hint
from `tools/list`. The working group is still discussing the download format.

## Register both sides

```rust
let store = Storage::bind().await?;
let mut server = Server::new(Tools);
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
The MCP connection uses rmcp's standard transport over an in-memory stream.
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

## Elicitation before a file transfer

An upload request is the specific `input_required` result that carries upload
targets. Only that result must omit `inputRequests`. A server can ask a
question in a separate round of the same logical call.

The [elicitation test](tests/elicitation.rs) registers an application layer
before Files. It asks a question and consumes the answer before forwarding
the call. For `fingerprint`, Files then requests the upload. After the PUT
succeeds, rmcp sends a third `tools/call` with the upload state and the same
arguments. It does not repeat the answer. For `export_report`, the second
call returns the download target directly.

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
- The server omits `inputRequests` on upload requests. The client follows
  [Files PR #24](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/pull/24)
  and treats `inputRequests: null` as absent. It rejects non-null values,
  including `{}`, and still requires a string `requestState`.
- Keep payload tracing off. Treat target URLs and request state as secrets.
  A failed transfer may leave staged bytes. If the retry response is lost or
  returns `-32602`, the outcome is unknown. Obtain fresh approval before
  starting a new call.
