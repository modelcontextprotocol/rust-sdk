---
applyTo: '**'
---

Fetch the official Markdown specification for the revision you are working on.
Use the stable date named in the [SDK README](../../README.md) for current
behavior, or the peer's negotiated date for compatibility questions.

Substitute that date for `{revision}` in the URL for the topic you need:

- Specification overview: `https://modelcontextprotocol.io/specification/{revision}.md`
- Changes since the previous revision: `https://modelcontextprotocol.io/specification/{revision}/changelog.md`
- Tool behavior: `https://modelcontextprotocol.io/specification/{revision}/server/tools.md`
- Protocol types: `https://modelcontextprotocol.io/specification/{revision}/schema.md`

For example, to see what changed in the July 2026 revision:

#fetch https://modelcontextprotocol.io/specification/2026-07-28/changelog.md

For other topics, follow the links in that revision's overview. Section paths
can change between revisions.
