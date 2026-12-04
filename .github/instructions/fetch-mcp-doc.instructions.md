---
applyTo: '**'
---

Replace `{revision}` in each URL with the protocol date in `YYYY-MM-DD` format. Use the negotiated revision for compatibility questions or the stable revision in the SDK README for current behavior. The directory below follows the stable layout. For older revisions, look up the topic under the selected date in the [documentation index](https://modelcontextprotocol.io/llms.txt).

# Overall
#fetch https://modelcontextprotocol.io/specification/{revision}/index.md

## Key Changes
#fetch https://modelcontextprotocol.io/specification/{revision}/changelog.md

## Deprecated Features
#fetch https://modelcontextprotocol.io/specification/{revision}/deprecated.md

## Architecture
#fetch https://modelcontextprotocol.io/specification/{revision}/architecture/index.md

# Base Protocol
## Overview
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/index.md

## Versioning and Compatibility
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/versioning.md

## Request Patterns
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/patterns/index.md

### Multi Round-Trip Requests
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/patterns/mrtr.md

### Subscriptions
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/patterns/subscriptions.md

### Cancellation
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/patterns/cancellation.md

### Progress
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/patterns/progress.md

## Transports
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/transports/index.md

### stdio
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/transports/stdio.md

### Streamable HTTP
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/transports/streamable-http.md

## Authorization
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/authorization/index.md

### Authorization Server Discovery
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/authorization/authorization-server-discovery.md

### Client Registration
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/authorization/client-registration.md

### Authorization Security Considerations
#fetch https://modelcontextprotocol.io/specification/{revision}/basic/authorization/security-considerations.md

# Client Features
## Roots
#fetch https://modelcontextprotocol.io/specification/{revision}/client/roots.md

## Sampling
#fetch https://modelcontextprotocol.io/specification/{revision}/client/sampling.md

## Elicitation
#fetch https://modelcontextprotocol.io/specification/{revision}/client/elicitation.md

# Server Features
## Overview
#fetch https://modelcontextprotocol.io/specification/{revision}/server/index.md

## Discovery
#fetch https://modelcontextprotocol.io/specification/{revision}/server/discover.md

## Prompts
#fetch https://modelcontextprotocol.io/specification/{revision}/server/prompts.md

## Resources
#fetch https://modelcontextprotocol.io/specification/{revision}/server/resources.md

## Tools
#fetch https://modelcontextprotocol.io/specification/{revision}/server/tools.md

## Utilities
### Caching
#fetch https://modelcontextprotocol.io/specification/{revision}/server/utilities/caching.md

### Completion
#fetch https://modelcontextprotocol.io/specification/{revision}/server/utilities/completion.md

### Logging
#fetch https://modelcontextprotocol.io/specification/{revision}/server/utilities/logging.md

### Pagination
#fetch https://modelcontextprotocol.io/specification/{revision}/server/utilities/pagination.md

# Schema Reference
#fetch https://modelcontextprotocol.io/specification/{revision}/schema.md
