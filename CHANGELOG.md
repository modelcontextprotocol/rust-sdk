# Changelog

This changelog covers `rmcp` and `rmcp-macros`.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [3.17.2](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.17.1...rmcp-v3.17.2) - 2026-12-28

### Fixed

- *(streamable-http-server)* do not persist a session when initialize is rejected ([#1784](https://github.com/modelcontextprotocol/rust-sdk/pull/1784))

## [3.17.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.17.0...rmcp-v3.17.1) - 2026-12-28

### Fixed

- *(service)* answer a request whose handler panics ([#1756](https://github.com/modelcontextprotocol/rust-sdk/pull/1756))
- *(transport)* do not reply to malformed notifications ([#1758](https://github.com/modelcontextprotocol/rust-sdk/pull/1758))
- *(service)* handle server-cancelled subscriptions cleanly when notification buffer is full ([#1714](https://github.com/modelcontextprotocol/rust-sdk/pull/1714))
- *(handler)* list wrapped handler prompts and transparent tools ([#1746](https://github.com/modelcontextprotocol/rust-sdk/pull/1746))
- *(client)* reject undeclared sampling tools with -32602 ([#1767](https://github.com/modelcontextprotocol/rust-sdk/pull/1767))
- *(macros)* advertise prompts when #[prompt_handler] sits above #[tool_handler] ([#1723](https://github.com/modelcontextprotocol/rust-sdk/pull/1723))
- *(model)* accept error codes written in float form ([#1774](https://github.com/modelcontextprotocol/rust-sdk/pull/1774))
- *(transport)* normalize WHATWG-allowed SSE lines in Streamable HTTP client ([#1786](https://github.com/modelcontextprotocol/rust-sdk/pull/1786))
- *(transport)* wait for in-flight session restore before serving ([#1793](https://github.com/modelcontextprotocol/rust-sdk/pull/1793))
- *(auth)* keep the OAuth state when start_authorization is cancelled ([#1745](https://github.com/modelcontextprotocol/rust-sdk/pull/1745))
- *(handler)* expose MRTR state to prompt handlers ([#1735](https://github.com/modelcontextprotocol/rust-sdk/pull/1735))
- *(transport)* reject duplicate Last-Event-Id headers ([#1715](https://github.com/modelcontextprotocol/rust-sdk/pull/1715))
- *(server)* remap resource-not-found from tools/call and skills handlers ([#1705](https://github.com/modelcontextprotocol/rust-sdk/pull/1705))
- *(transport)* clear the SSE resume cursor on an empty event ID ([#1687](https://github.com/modelcontextprotocol/rust-sdk/pull/1687))
- *(macros)* keep hand-written list_prompts and get_prompt under #[prompt_handler] ([#1699](https://github.com/modelcontextprotocol/rust-sdk/pull/1699))
- *(auth)* reject empty client IDs in OAuth registration ([#1690](https://github.com/modelcontextprotocol/rust-sdk/pull/1690))
- *(streamable-http-server)* accept notifications without Mcp-Method ([#1650](https://github.com/modelcontextprotocol/rust-sdk/pull/1650))
- *(client)* accept empty results that carry _meta ([#1663](https://github.com/modelcontextprotocol/rust-sdk/pull/1663))
- *(transport)* return errors without an id to the request that was posted ([#1681](https://github.com/modelcontextprotocol/rust-sdk/pull/1681))
- *(transport)* return 404 for sessions closed during dispatch ([#1700](https://github.com/modelcontextprotocol/rust-sdk/pull/1700))

### Other

- add tiingo-mcp to built with rmcp list ([#1759](https://github.com/modelcontextprotocol/rust-sdk/pull/1759))
- *(streamable-http-server)* check the notification Mcp-Method mismatch message ([#1777](https://github.com/modelcontextprotocol/rust-sdk/pull/1777))
- *(auth)* say which server set_expected_issuer is compared with ([#1743](https://github.com/modelcontextprotocol/rust-sdk/pull/1743))

## [3.17.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.16.0...rmcp-v3.17.0) - 2026-12-22

### Added

- *(auth)* require the callback issuer when authorization is on another origin ([#1717](https://github.com/modelcontextprotocol/rust-sdk/pull/1717))
- *(auth)* complete a code exchange only for the server the authorization started with ([#1703](https://github.com/modelcontextprotocol/rust-sdk/pull/1703))

### Fixed

- *(auth)* honor redirect_uri in OAuthState::request_scope_upgrade ([#1652](https://github.com/modelcontextprotocol/rust-sdk/pull/1652))
- *(auth)* stop a token endpoint from matching a recorded issuer ([#1709](https://github.com/modelcontextprotocol/rust-sdk/pull/1709))
- *(macros)* default server info to the caller's crate ([#1711](https://github.com/modelcontextprotocol/rust-sdk/pull/1711))
- *(macros)* honor cfg on tool and prompt routes ([#1607](https://github.com/modelcontextprotocol/rust-sdk/pull/1607))

### Other

- bump Rust toolchain to 1.99 ([#1730](https://github.com/modelcontextprotocol/rust-sdk/pull/1730))
- maintain a top-level SDK changelog with release-plz ([#1719](https://github.com/modelcontextprotocol/rust-sdk/pull/1719))
- move the contribution guide to the repository root ([#1718](https://github.com/modelcontextprotocol/rust-sdk/pull/1718))

## [3.16.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.15.0...rmcp-v3.16.0) - 2026-12-17

### Added

- *(auth)* let callers set the expected authorization server issuer ([#1678](https://github.com/modelcontextprotocol/rust-sdk/pull/1678))
- *(auth)* discard stored tokens when the authorization server's issuer can't be confirmed ([#1677](https://github.com/modelcontextprotocol/rust-sdk/pull/1677))

### Fixed

- *(client)* reject server-to-client requests on 2026-07-28 ([#1665](https://github.com/modelcontextprotocol/rust-sdk/pull/1665))
- *(transport)* reject duplicate Mcp-Session-Id and MCP-Protocol-Version headers ([#1668](https://github.com/modelcontextprotocol/rust-sdk/pull/1668))
- *(server)* unblock peer use in initialize ([#1647](https://github.com/modelcontextprotocol/rust-sdk/pull/1647))
- *(transport)* stop a launched server when the child process shuts down ([#1653](https://github.com/modelcontextprotocol/rust-sdk/pull/1653))

## [3.15.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.14.0...rmcp-v3.15.0) - 2026-12-15

### Added

- *(deps)* make sha2 optional behind a default feature ([#1508](https://github.com/modelcontextprotocol/rust-sdk/pull/1508))

### Fixed

- *(auth)* read well-known metadata before probing the resource ([#1634](https://github.com/modelcontextprotocol/rust-sdk/pull/1634))
- *(server)* add missing resultType on 2026-07-28 ([#1658](https://github.com/modelcontextprotocol/rust-sdk/pull/1658))
- *(deps)* pin rmcp-macros to exact workspace version ([#1660](https://github.com/modelcontextprotocol/rust-sdk/pull/1660))
- *(transport)* release stdio buffers after large messages ([#1657](https://github.com/modelcontextprotocol/rust-sdk/pull/1657))
- *(auth)* check the issuer of every authorization metadata URL ([#1645](https://github.com/modelcontextprotocol/rust-sdk/pull/1645))

### Other

- *(service)* explain how to bound server startup ([#1635](https://github.com/modelcontextprotocol/rust-sdk/pull/1635))

## [3.14.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.13.0...rmcp-v3.14.0) - 2026-12-14

### Added

- *(transport)* re-export process-wrap for child processes ([#1568](https://github.com/modelcontextprotocol/rust-sdk/pull/1568))
- *(client)* report typed response decode errors ([#1473](https://github.com/modelcontextprotocol/rust-sdk/pull/1473))
- *(auth)* expose the OAuth address policy for custom HTTP clients ([#1633](https://github.com/modelcontextprotocol/rust-sdk/pull/1633))

### Fixed

- *(streamable-http)* wait for the session worker before acknowledging a session close ([#1602](https://github.com/modelcontextprotocol/rust-sdk/pull/1602))
- *(client)* reject elicitation requests for undeclared modes with -32602 ([#1597](https://github.com/modelcontextprotocol/rust-sdk/pull/1597))
- *(client)* skip input handling on the final MRTR round ([#1594](https://github.com/modelcontextprotocol/rust-sdk/pull/1594))
- *(client)* reject unsupported protocol versions in initialize result ([#1603](https://github.com/modelcontextprotocol/rust-sdk/pull/1603))
- *(transport)* skip blank lines in JsonRpcMessageCodec ([#1639](https://github.com/modelcontextprotocol/rust-sdk/pull/1639))
- *(model)* reject non-object params instead of sending an empty object ([#1599](https://github.com/modelcontextprotocol/rust-sdk/pull/1599))
- *(model)* accept float-form schema integers ([#1604](https://github.com/modelcontextprotocol/rust-sdk/pull/1604))
- *(auth)* reject CIMD client IDs with userinfo, fragments or dot segments ([#1626](https://github.com/modelcontextprotocol/rust-sdk/pull/1626))
- *(transport)* answer 404 once a session's worker has quit ([#1637](https://github.com/modelcontextprotocol/rust-sdk/pull/1637))
- *(macros)* drop the r# prefix from default tool and prompt names ([#1619](https://github.com/modelcontextprotocol/rust-sdk/pull/1619))
- *(test)* run the stream recovery pause test on a paused clock ([#1638](https://github.com/modelcontextprotocol/rust-sdk/pull/1638))
- *(auth)* keep explicit default port in advertised issuer ([#1498](https://github.com/modelcontextprotocol/rust-sdk/pull/1498))
- *(transport)* stop keeping a session and GET stream at 2026-07-28 ([#1256](https://github.com/modelcontextprotocol/rust-sdk/pull/1256))
- *(transport)* expose real client info in stateless mode ([#1615](https://github.com/modelcontextprotocol/rust-sdk/pull/1615))
- *(transport)* keep decoding after a skipped line in JsonRpcMessageCodec ([#1629](https://github.com/modelcontextprotocol/rust-sdk/pull/1629))
- *(transport)* answer DELETE for an unknown session with 404 ([#1624](https://github.com/modelcontextprotocol/rust-sdk/pull/1624))
- *(test)* make two tests pass on Windows ([#1618](https://github.com/modelcontextprotocol/rust-sdk/pull/1618))
- *(test)* time out stalled stdio reads per line ([#1616](https://github.com/modelcontextprotocol/rust-sdk/pull/1616))
- *(service)* log service start, not initialize ([#1617](https://github.com/modelcontextprotocol/rust-sdk/pull/1617))
- *(service)* keep cancellation writes from blocking request timeouts ([#1531](https://github.com/modelcontextprotocol/rust-sdk/pull/1531))
- *(transport)* compare integer Mcp-Param headers numerically ([#1593](https://github.com/modelcontextprotocol/rust-sdk/pull/1593))

### Other

- *(transport)* point the line-length error at TokioChildProcessBuilder::max_line_length too ([#1649](https://github.com/modelcontextprotocol/rust-sdk/pull/1649))
- add rmcp-codemode to related projects ([#1632](https://github.com/modelcontextprotocol/rust-sdk/pull/1632))

### Fixed

- *(model)* accept integer bounds written in float form ([#1581](https://github.com/modelcontextprotocol/rust-sdk/issues/1581))

## [3.13.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.12.1...rmcp-v3.13.0) - 2026-12-09

### Added

- *(transport)* add max_line_length to TokioChildProcessBuilder ([#1522](https://github.com/modelcontextprotocol/rust-sdk/pull/1522))

### Fixed

- *(transport)* make transports enable their role ([#1600](https://github.com/modelcontextprotocol/rust-sdk/pull/1600))
- *(server)* reject unissued list cursors ([#1497](https://github.com/modelcontextprotocol/rust-sdk/pull/1497))
- *(transport)* finish a message left in the sink when `SinkStreamTransport` closes ([#1574](https://github.com/modelcontextprotocol/rust-sdk/pull/1574))
- *(handler)* keep RequestContext meta on extract ([#1583](https://github.com/modelcontextprotocol/rust-sdk/pull/1583))
- *(server)* fail a task whose operation panics ([#1596](https://github.com/modelcontextprotocol/rust-sdk/pull/1596))
- *(transport)* keep session with open GET stream ([#1598](https://github.com/modelcontextprotocol/rust-sdk/pull/1598))
- *(server)* withdraw a task input request when its future is dropped ([#1588](https://github.com/modelcontextprotocol/rust-sdk/pull/1588))
- *(transport)* replay only events after Last-Event-ID on resume ([#1578](https://github.com/modelcontextprotocol/rust-sdk/pull/1578))
- *(transport)* honor retry policy and server retry interval on SSE stream errors ([#1572](https://github.com/modelcontextprotocol/rust-sdk/pull/1572))
- *(auth)* preserve OAuthState on failed and wrong-state transitions ([#1586](https://github.com/modelcontextprotocol/rust-sdk/pull/1586))
- *(service)* log request payloads at trace only ([#1562](https://github.com/modelcontextprotocol/rust-sdk/pull/1562))
- *(transport)* fail pending requests promptly on oversized responses ([#1552](https://github.com/modelcontextprotocol/rust-sdk/pull/1552))
- *(transport)* finish a stdio frame whose send future is dropped ([#1558](https://github.com/modelcontextprotocol/rust-sdk/pull/1558))
- *(server)* reject setLevel outside legacy lifecycle ([#1563](https://github.com/modelcontextprotocol/rust-sdk/pull/1563))
- *(transport)* make the session feature build with the server role ([#1559](https://github.com/modelcontextprotocol/rust-sdk/pull/1559))
- *(model)* reject a number beyond f32 in f32 fields ([#1554](https://github.com/modelcontextprotocol/rust-sdk/pull/1554))
- *(transport)* cache tool headers when draining SSE replies ([#1539](https://github.com/modelcontextprotocol/rust-sdk/pull/1539))
- *(test)* accept flattened license symlinks ([#1537](https://github.com/modelcontextprotocol/rust-sdk/pull/1537))
- *(service)* stop progress for a request once its cancellation is read ([#1549](https://github.com/modelcontextprotocol/rust-sdk/pull/1549))
- *(rmcp)* reject null CallToolRequestParams fields and ignore pre-init cancellations ([#1532](https://github.com/modelcontextprotocol/rust-sdk/pull/1532))
- *(model)* preserve choices for optional elicitation enums ([#1550](https://github.com/modelcontextprotocol/rust-sdk/pull/1550))
- *(transport)* keep session alive while a request is in flight ([#1535](https://github.com/modelcontextprotocol/rust-sdk/pull/1535))
- support targets without 64-bit atomics ([#1538](https://github.com/modelcontextprotocol/rust-sdk/pull/1538))

### Other

- *(client)* allow concurrent response cache lookups ([#1545](https://github.com/modelcontextprotocol/rust-sdk/pull/1545))
- *(server)* remove locks from thread-local schema caches ([#1544](https://github.com/modelcontextprotocol/rust-sdk/pull/1544))

### Changed

- *(transport)* the service loop may now drop a `Transport::send` future before it completes while the session continues (a pending progress write of a request the peer cancelled); a transport must not leave a partial message on the wire when its send future is dropped ([#1549](https://github.com/modelcontextprotocol/rust-sdk/pull/1549))

## [3.12.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.12.0...rmcp-v3.12.1) - 2026-12-02

### Fixed

- *(server)* validate requests served by Router ([#1536](https://github.com/modelcontextprotocol/rust-sdk/pull/1536))
- *(transport)* keep the server SSE retry interval across reconnects ([#1519](https://github.com/modelcontextprotocol/rust-sdk/pull/1519))
- *(server)* advertise Router capabilities in initialize and discover ([#1515](https://github.com/modelcontextprotocol/rust-sdk/pull/1515))
- *(server)* tolerate a client notification during the bootstrap window ([#1506](https://github.com/modelcontextprotocol/rust-sdk/pull/1506))
- *(model)* omit params instead of sending null in custom requests and notifications ([#1517](https://github.com/modelcontextprotocol/rust-sdk/pull/1517))
- *(client)* do not serve stale cache on authoritative MCP errors ([#1521](https://github.com/modelcontextprotocol/rust-sdk/pull/1521))
- *(transport)* reply to oversized stdio requests ([#1471](https://github.com/modelcontextprotocol/rust-sdk/pull/1471))
- *(auth)* accept AS-granted scopes beyond the ID-JAG in EMA flow ([#1481](https://github.com/modelcontextprotocol/rust-sdk/pull/1481))
- *(service)* keep peer messaging active during response drain ([#1524](https://github.com/modelcontextprotocol/rust-sdk/pull/1524))

### Other

- *(deps)* update process-wrap requirement from 10.0 to 11.0 ([#1542](https://github.com/modelcontextprotocol/rust-sdk/pull/1542))
- rename the contribution guide to CONTRIBUTING.md ([#1526](https://github.com/modelcontextprotocol/rust-sdk/pull/1526))
- *(deps)* update jsonwebtoken requirement from 11 to 12 ([#1541](https://github.com/modelcontextprotocol/rust-sdk/pull/1541))
- *(rmcp)* cover _meta alongside custom and tool fields in ServerResult ([#1197](https://github.com/modelcontextprotocol/rust-sdk/pull/1197))
- add rmcp-apps to the extending rmcp list ([#1502](https://github.com/modelcontextprotocol/rust-sdk/pull/1502))
- mount Streamable HTTP examples with route_service ([#1490](https://github.com/modelcontextprotocol/rust-sdk/pull/1490))

## [3.12.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.11.0...rmcp-v3.12.0) - 2026-11-26

### Added

- *(deps)* make chrono optional behind a default feature ([#1474](https://github.com/modelcontextprotocol/rust-sdk/pull/1474))

### Fixed

- *(client)* cap list_all_* pagination like the MRTR round cap ([#1457](https://github.com/modelcontextprotocol/rust-sdk/pull/1457))
- *(model)* keep typed results for numeric cache TTLs ([#1493](https://github.com/modelcontextprotocol/rust-sdk/pull/1493))
- *(transport)* retain completed request-wise SSE cache for resume ([#1487](https://github.com/modelcontextprotocol/rust-sdk/pull/1487))
- *(client)* treat a 404 on an SSE resume GET as session expired ([#1477](https://github.com/modelcontextprotocol/rust-sdk/pull/1477))
- *(macros)* keep doc comment descriptions when other attributes follow ([#1485](https://github.com/modelcontextprotocol/rust-sdk/pull/1485))
- *(model)* keep unknown capability fields on ServerCapabilities and ClientCapabilities ([#1468](https://github.com/modelcontextprotocol/rust-sdk/pull/1468))
- *(auth)* accept same-origin issuers at any address ([#1467](https://github.com/modelcontextprotocol/rust-sdk/pull/1467))
- *(transport)* answer malformed Streamable HTTP bodies with 400 ([#1464](https://github.com/modelcontextprotocol/rust-sdk/pull/1464))
- *(server)* omit cache hints for legacy peers ([#1470](https://github.com/modelcontextprotocol/rust-sdk/pull/1470))
- *(client)* ignore late discovery replies after legacy fallback ([#1436](https://github.com/modelcontextprotocol/rust-sdk/pull/1436))

## [3.11.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.10.0...rmcp-v3.11.0) - 2026-11-17

### Added

- *(client)* merge cache hints across list pages ([#1429](https://github.com/modelcontextprotocol/rust-sdk/pull/1429))

### Fixed

- *(auth)* avoid refreshing short-lived access tokens on every call ([#1450](https://github.com/modelcontextprotocol/rust-sdk/pull/1450))
- *(service)* expose auth challenge on ServiceError::TransportSend ([#1462](https://github.com/modelcontextprotocol/rust-sdk/pull/1462))
- *(auth)* omit scope on refresh unless caller sets one ([#1433](https://github.com/modelcontextprotocol/rust-sdk/pull/1433))
- *(auth)* allow same-origin IPv6 ULA issuers ([#1393](https://github.com/modelcontextprotocol/rust-sdk/pull/1393))
- *(client)* accept tool results without content ([#1434](https://github.com/modelcontextprotocol/rust-sdk/pull/1434))
- *(client)* keep private scope when merging pages ([#1463](https://github.com/modelcontextprotocol/rust-sdk/pull/1463))
- *(transport)* match unix-socket media types case-insensitively ([#1453](https://github.com/modelcontextprotocol/rust-sdk/pull/1453))
- *(server)* omit non-object tool output for legacy peers ([#1340](https://github.com/modelcontextprotocol/rust-sdk/pull/1340))
- reject unadvertised capability methods by default ([#1446](https://github.com/modelcontextprotocol/rust-sdk/pull/1446))
- *(skills)* harden URI keys and catalog reads ([#1452](https://github.com/modelcontextprotocol/rust-sdk/pull/1452))
- *(server)* send skill text with NUL bytes as a blob ([#1439](https://github.com/modelcontextprotocol/rust-sdk/pull/1439))
- *(model)* validate elicitation enum defaults against min/max items in any setter order ([#1455](https://github.com/modelcontextprotocol/rust-sdk/pull/1455))
- *(transport)* bound buffered Streamable HTTP responses ([#1246](https://github.com/modelcontextprotocol/rust-sdk/pull/1246))
- *(transport)* accept any 2xx reply for notification-only POSTs ([#1424](https://github.com/modelcontextprotocol/rust-sdk/pull/1424))
- *(skills)* validate percent-encoded skill names ([#1431](https://github.com/modelcontextprotocol/rust-sdk/pull/1431))
- *(skills)* prevent symlink swaps during catalog loads ([#1438](https://github.com/modelcontextprotocol/rust-sdk/pull/1438))
- *(transport)* match reqwest response media types exactly ([#1390](https://github.com/modelcontextprotocol/rust-sdk/pull/1390))

### Other

- add polymarket-agent and tokio-prompt-orchestrator to built with rmcp list ([#1459](https://github.com/modelcontextprotocol/rust-sdk/pull/1459))

## [3.10.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.9.0...rmcp-v3.10.0) - 2026-11-12

### Added

- load skills from a directory tree ([#1409](https://github.com/modelcontextprotocol/rust-sdk/pull/1409))

### Fixed

- preserve tools with dependency property-name maps ([#1428](https://github.com/modelcontextprotocol/rust-sdk/pull/1428))

### Other

- *(macros)* document the Send limitation on async #[tool]/#[prompt] bodies ([#1396](https://github.com/modelcontextprotocol/rust-sdk/pull/1396))
- *(service)* clarify startup and stdio lifecycle ([#1387](https://github.com/modelcontextprotocol/rust-sdk/pull/1387))

## [3.9.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.8.0...rmcp-v3.9.0) - 2026-11-05

### Added

- *(auth)* structure protected resource discovery errors ([#1305](https://github.com/modelcontextprotocol/rust-sdk/pull/1305))
- *(transport)* log followed same-origin redirects at debug level ([#1417](https://github.com/modelcontextprotocol/rust-sdk/pull/1417))
- support the Skills extension (SEP-2640) ([#1392](https://github.com/modelcontextprotocol/rust-sdk/pull/1392))

### Fixed

- *(model)* don't treat _meta alone as a CallToolResult ([#1405](https://github.com/modelcontextprotocol/rust-sdk/pull/1405))
- *(client)* keep ProgressDispatcher lock off the await path ([#1310](https://github.com/modelcontextprotocol/rust-sdk/pull/1310))
- *(auth)* refresh with only granted scopes ([#1331](https://github.com/modelcontextprotocol/rust-sdk/pull/1331))
- streamable-http server: stateful session workers ignore config.canc ([#1427](https://github.com/modelcontextprotocol/rust-sdk/pull/1427))
- *(skills)* enforce manifest boundaries and capability negotiation ([#1412](https://github.com/modelcontextprotocol/rust-sdk/pull/1412))
- *(transport)* send SIGTERM before killing a child process on graceful shutdown ([#1379](https://github.com/modelcontextprotocol/rust-sdk/pull/1379))
- *(handler)* generate a tool's outputSchema for the serialize contract ([#1378](https://github.com/modelcontextprotocol/rust-sdk/pull/1378))
- *(server)* reject server-to-client requests on discover sessions ([#1397](https://github.com/modelcontextprotocol/rust-sdk/pull/1397))
- *(auth)* accept ID-JAGs without a resource claim ([#1406](https://github.com/modelcontextprotocol/rust-sdk/pull/1406))
- *(rmcp)* reject Mcp-Param headers with invalid characters ([#1414](https://github.com/modelcontextprotocol/rust-sdk/pull/1414))
- *(transport)* match explicit HTTP media types and Accept quality values ([#1382](https://github.com/modelcontextprotocol/rust-sdk/pull/1382))
- *(model)* accept URL elicitation requests without elicitationId ([#1383](https://github.com/modelcontextprotocol/rust-sdk/pull/1383))
- *(transport)* preserve protocol error replies across cancellation ([#1370](https://github.com/modelcontextprotocol/rust-sdk/pull/1370))

### Other

- *(transport)* fix spell-check failures in response-limit tests ([#1432](https://github.com/modelcontextprotocol/rust-sdk/pull/1432))
- Merge commit from fork
- *(deps)* update rstest requirement from 0.27.0 to 0.28.0 ([#1422](https://github.com/modelcontextprotocol/rust-sdk/pull/1422))
- *(client)* point on_*_list_changed callbacks to Peer::listen ([#1402](https://github.com/modelcontextprotocol/rust-sdk/pull/1402))
- add Voltip to built with rmcp list ([#1401](https://github.com/modelcontextprotocol/rust-sdk/pull/1401))

## [3.8.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.7.0...rmcp-v3.8.0) - 2026-10-23

### Added

- *(transport)* expose body-free HTTP status errors ([#1386](https://github.com/modelcontextprotocol/rust-sdk/pull/1386))

### Fixed

- *(client)* stop SSE reconnects on permanent GET errors ([#1363](https://github.com/modelcontextprotocol/rust-sdk/pull/1363))

## [3.7.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.6.0...rmcp-v3.7.0) - 2026-10-22

### Added

- *(auth)* support OIDC ID-token subjects in enterprise exchange ([#1385](https://github.com/modelcontextprotocol/rust-sdk/pull/1385))

### Fixed

- *(auth)* allow cross-origin resource_metadata urls ([#1302](https://github.com/modelcontextprotocol/rust-sdk/pull/1302))
- *(transport)* keep 401/403 status when the body is a JSON-RPC error ([#1341](https://github.com/modelcontextprotocol/rust-sdk/pull/1341))

### Other

- Merge commit from fork

## [3.6.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.5.1...rmcp-v3.6.0) - 2026-10-19

### Added

- *(client)* cancel an abandoned tools/call, prompts/get or resources/read ([#1344](https://github.com/modelcontextprotocol/rust-sdk/pull/1344))
- *(auth)* add initial authorization scope selection ([#1352](https://github.com/modelcontextprotocol/rust-sdk/pull/1352))
- *(transport)* add non-blocking stdio_pipes transport ([#1304](https://github.com/modelcontextprotocol/rust-sdk/pull/1304))

### Fixed

- *(server)* reject requests to 2026-07-28 clients ([#1326](https://github.com/modelcontextprotocol/rust-sdk/pull/1326))
- *(streamable-http-server)* look up tool schemas per request ([#1349](https://github.com/modelcontextprotocol/rust-sdk/pull/1349))
- *(transport)* follow same-origin 307/308 redirects in the default Streamable HTTP client ([#1367](https://github.com/modelcontextprotocol/rust-sdk/pull/1367))
- *(streamable-http-server)* answer a session-less non-initialize POST with 400 ([#1377](https://github.com/modelcontextprotocol/rust-sdk/pull/1377))
- *(model)* read a request id written in float form as that integer ([#1346](https://github.com/modelcontextprotocol/rust-sdk/pull/1346))
- *(client)* answer a server ping during the initialize handshake ([#1366](https://github.com/modelcontextprotocol/rust-sdk/pull/1366))
- *(transport)* accept nested x-mcp-header annotations ([#1359](https://github.com/modelcontextprotocol/rust-sdk/pull/1359))
- *(streamable-http-client)* handle error responses to initialize ([#1361](https://github.com/modelcontextprotocol/rust-sdk/pull/1361))
- *(transport)* bound the incoming line buffer in AsyncRwTransport ([#1049](https://github.com/modelcontextprotocol/rust-sdk/pull/1049))
- *(model)* reject malformed JSON-RPC messages with conflicting result and error fields ([#1283](https://github.com/modelcontextprotocol/rust-sdk/pull/1283)) ([#1287](https://github.com/modelcontextprotocol/rust-sdk/pull/1287))
- ship LICENSE in rmcp and rmcp-macros crates ([#1342](https://github.com/modelcontextprotocol/rust-sdk/pull/1342))
- *(streamable-http-server)* release the session map lock before waiting on a session ([#1323](https://github.com/modelcontextprotocol/rust-sdk/pull/1323))
- *(rmcp)* gate client- and server-only helpers behind their features ([#1329](https://github.com/modelcontextprotocol/rust-sdk/pull/1329))
- cancel pending request tokens after transport EOF ([#1333](https://github.com/modelcontextprotocol/rust-sdk/pull/1333))
- *(rmcp)* import base64-only prompt content types under the feature ([#1314](https://github.com/modelcontextprotocol/rust-sdk/pull/1314))

### Other

- combine AI issue triage with a maintainer rotation as the responsible reviewer ([#1260](https://github.com/modelcontextprotocol/rust-sdk/pull/1260))

## [3.5.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.5.0...rmcp-v3.5.1) - 2026-10-05

### Fixed

- *(server)* keep discover lifecycle bootstrap-neutral ([#1248](https://github.com/modelcontextprotocol/rust-sdk/pull/1248))
- keep handler-generated invalid params errors in-band ([#1322](https://github.com/modelcontextprotocol/rust-sdk/pull/1322))
- *(model)* export object! macro without macros feature ([#1318](https://github.com/modelcontextprotocol/rust-sdk/pull/1318))
- *(server)* default missing cache hints for 2026-07-28 peers ([#1308](https://github.com/modelcontextprotocol/rust-sdk/pull/1308))

### Other

- [rmcp] Notify credential stores when a refresh token is rejected ([#1285](https://github.com/modelcontextprotocol/rust-sdk/pull/1285))

## [3.5.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.4.1...rmcp-v3.5.0) - 2026-09-27

### Added

- update LATEST and add LATEST_WITH_INITIALIZE ([#1105](https://github.com/modelcontextprotocol/rust-sdk/pull/1105))

### Fixed

- *(model)* decode float fields through serde_json::Number ([#1300](https://github.com/modelcontextprotocol/rust-sdk/pull/1300))
- *(rmcp)* reject duplicate sep-2243 headers ([#1274](https://github.com/modelcontextprotocol/rust-sdk/pull/1274))
- *(transport)* match explicit default ports in Origin allowlist ([#1270](https://github.com/modelcontextprotocol/rust-sdk/pull/1270))
- *(rmcp)* tolerate empty cacheScope instead of silently dropping the whole result ([#1281](https://github.com/modelcontextprotocol/rust-sdk/pull/1281))
- *(model)* preserve explicit null structuredContent in CallToolResult ([#1295](https://github.com/modelcontextprotocol/rust-sdk/pull/1295))

### Other

- cargo fmt fixes on validate_standard_headers changes ([#1275](https://github.com/modelcontextprotocol/rust-sdk/pull/1275))

## [3.4.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.4.0...rmcp-v3.4.1) - 2026-09-23

### Fixed

- *(transport)* fall back after JSON discover rejections ([#1288](https://github.com/modelcontextprotocol/rust-sdk/pull/1288))
- *(macros)* accept const paths and concat! in tool/prompt descriptions ([#1243](https://github.com/modelcontextprotocol/rust-sdk/pull/1243))

### Other

- *(deps)* update rstest requirement from 0.26.1 to 0.27.0 ([#1276](https://github.com/modelcontextprotocol/rust-sdk/pull/1276))

## [3.4.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.3.0...rmcp-v3.4.0) - 2026-09-15

### Added

- *(model)* add ServerConfig and ClientConfig ([#1266](https://github.com/modelcontextprotocol/rust-sdk/pull/1266))

### Fixed

- *(rmcp)* use ServerConfig in cancellation test ([#1273](https://github.com/modelcontextprotocol/rust-sdk/pull/1273))
- *(rmcp)* route peer cancellation by lifecycle ([#1262](https://github.com/modelcontextprotocol/rust-sdk/pull/1262))
- run first pre-init request in service loop ([#1263](https://github.com/modelcontextprotocol/rust-sdk/pull/1263))
- *(auth)* let url origin decide prm discovery ([#1264](https://github.com/modelcontextprotocol/rust-sdk/pull/1264))
- *(model)* deprecate ServerInfo and ClientInfo aliases ([#1156](https://github.com/modelcontextprotocol/rust-sdk/pull/1156))
- *(auth)* ignore non-metadata JSON when probing for protected resource metadata ([#1204](https://github.com/modelcontextprotocol/rust-sdk/pull/1204))
- do not treat malformed JSON 200 as Accepted for requests ([#1208](https://github.com/modelcontextprotocol/rust-sdk/pull/1208))
- *(streamable-http-server)* map handler-generated HeaderMismatch to HTTP 400 ([#1259](https://github.com/modelcontextprotocol/rust-sdk/pull/1259))
- *(http)* enforce Origin validation semantics ([#1192](https://github.com/modelcontextprotocol/rust-sdk/pull/1192))

## [3.3.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.2.0...rmcp-v3.3.0) - 2026-09-10

### Added

- add ServerHandler::negotiate_initialize ([#1247](https://github.com/modelcontextprotocol/rust-sdk/pull/1247))
- *(macros)* reject empty tool_router ([#1233](https://github.com/modelcontextprotocol/rust-sdk/pull/1233))
- *(auth)* add enterprise refresh-token and ID-JAG exchanges ([#1234](https://github.com/modelcontextprotocol/rust-sdk/pull/1234))

### Fixed

- *(sse)* saturate exponential reconnect backoff to avoid overflow panic ([#1231](https://github.com/modelcontextprotocol/rust-sdk/pull/1231))
- resolve clippy warnings across workspace ([#1195](https://github.com/modelcontextprotocol/rust-sdk/pull/1195))
- *(auth)* unify refresh checks and error handling ([#1236](https://github.com/modelcontextprotocol/rust-sdk/pull/1236))

### Other

- *(deps)* update process-wrap requirement from 9.0 to 10.0 ([#1229](https://github.com/modelcontextprotocol/rust-sdk/pull/1229))

## [3.2.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.1.4...rmcp-v3.2.0) - 2026-08-31

### Added

- *(auth)* coordinate OAuth refreshes through credential stores ([#1232](https://github.com/modelcontextprotocol/rust-sdk/pull/1232))
- add request-state key rotation ([#1128](https://github.com/modelcontextprotocol/rust-sdk/pull/1128))

### Fixed

- keep initialize on legacy protocol versions ([#1228](https://github.com/modelcontextprotocol/rust-sdk/pull/1228))
- *(transport)* fall back after sessionless HTTP discover rejections ([#1211](https://github.com/modelcontextprotocol/rust-sdk/pull/1211))
- allow concurrent streamable http requests ([#1186](https://github.com/modelcontextprotocol/rust-sdk/pull/1186))

## [3.1.4](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.1.3...rmcp-v3.1.4) - 2026-08-18

### Fixed

- *(rmcp)* preserve elicitation requestedSchema $schema dialect ([#1176](https://github.com/modelcontextprotocol/rust-sdk/pull/1176))
- harden signing key handling ([#1166](https://github.com/modelcontextprotocol/rust-sdk/pull/1166))
- report pre-init metadata errors ([#1160](https://github.com/modelcontextprotocol/rust-sdk/pull/1160))

## [3.1.3](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.1.2...rmcp-v3.1.3) - 2026-08-17

### Fixed

- *(auth)* ignore query parameters when matching resources ([#1177](https://github.com/modelcontextprotocol/rust-sdk/pull/1177))
- *(auth)* retain state until issuer validation ([#1167](https://github.com/modelcontextprotocol/rust-sdk/pull/1167))
- *(model)* preserve elicitation property order metadata ([#1150](https://github.com/modelcontextprotocol/rust-sdk/pull/1150))
- time out auto discovery probe ([#1149](https://github.com/modelcontextprotocol/rust-sdk/pull/1149))
- *(client)* classify discover outcome at source, not at the error type ([#1133](https://github.com/modelcontextprotocol/rust-sdk/pull/1133))

### Other

- Fix typo in to_authorized_http_client doc comment ([#1158](https://github.com/modelcontextprotocol/rust-sdk/pull/1158))

## [3.1.2](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.1.1...rmcp-v3.1.2) - 2026-08-07

### Fixed

- *(auth)* map 401/403 challenges on the SSE GET stream ([#1152](https://github.com/modelcontextprotocol/rust-sdk/pull/1152))
- *(sse)* loop instead of recursing when skipping SSE events ([#1146](https://github.com/modelcontextprotocol/rust-sdk/pull/1146))
- *(auth)* preserve issuer trailing slash during discovery ([#1145](https://github.com/modelcontextprotocol/rust-sdk/pull/1145))

## [3.1.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.1.0...rmcp-v3.1.1) - 2026-08-05

### Fixed

- emit cache hints from handler macros ([#1120](https://github.com/modelcontextprotocol/rust-sdk/pull/1120))
- expose MRTR state to tool handlers ([#1104](https://github.com/modelcontextprotocol/rust-sdk/pull/1104))
- disambiguate input-required results ([#1103](https://github.com/modelcontextprotocol/rust-sdk/pull/1103))

### Other

- make async-trait optional ([#1119](https://github.com/modelcontextprotocol/rust-sdk/pull/1119))
- upgrade darling and syn ([#1138](https://github.com/modelcontextprotocol/rust-sdk/pull/1138))

## [3.1.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.1...rmcp-v3.1.0) - 2026-07-31

### Added

- classify authorization-required errors ([#1056](https://github.com/modelcontextprotocol/rust-sdk/pull/1056))
- add strict stateless protocol metadata validation ([#1091](https://github.com/modelcontextprotocol/rust-sdk/pull/1091))
- SEP-2260 stream-based enforcement of client receive-side request association ([#1055](https://github.com/modelcontextprotocol/rust-sdk/pull/1055))

### Fixed

- *(model)* decode metadata-bearing input-required results affecting mrtr ([#1097](https://github.com/modelcontextprotocol/rust-sdk/pull/1097))
- require metadata for modern HTTP requests ([#1089](https://github.com/modelcontextprotocol/rust-sdk/pull/1089))
- honor supported_protocol_versions when negotiating initialize ([#1093](https://github.com/modelcontextprotocol/rust-sdk/pull/1093))

### Other

- document the ping utility with examples ([#1106](https://github.com/modelcontextprotocol/rust-sdk/pull/1106))
- complete Tier 1 feature docs and finalize roadmap ([#1101](https://github.com/modelcontextprotocol/rust-sdk/pull/1101))
- *(conformance)* meeting requirements for tier 1 ([#1087](https://github.com/modelcontextprotocol/rust-sdk/pull/1087))

## [3.0.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.0...rmcp-v3.0.1) - 2026-07-29

### Fixed

- *(auth)* use discovered resource for token refresh ([#1084](https://github.com/modelcontextprotocol/rust-sdk/pull/1084))
- return header mismatch for missing protocol header ([#1083](https://github.com/modelcontextprotocol/rust-sdk/pull/1083))
- negotiate stateless initialize versions ([#1080](https://github.com/modelcontextprotocol/rust-sdk/pull/1080))
- stamp server info on graceful subscription results ([#1078](https://github.com/modelcontextprotocol/rust-sdk/pull/1078))

## [3.0.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.0-beta.5...rmcp-v3.0.0) - 2026-07-28

This release adds support for MCP 2026-07-28. See the [breaking changes](https://github.com/modelcontextprotocol/rust-sdk/releases/tag/rmcp-v3.0.0) and [migration guide](https://github.com/modelcontextprotocol/rust-sdk/discussions/969).

### Fixed

- recognize 2026 MCP methods ([#1076](https://github.com/modelcontextprotocol/rust-sdk/pull/1076))

## [3.0.0-beta.5](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.0-beta.4...rmcp-v3.0.0-beta.5) - 2026-07-28

### Fixed

- [**breaking**] remove server_info from DiscoverResult ([#1065](https://github.com/modelcontextprotocol/rust-sdk/pull/1065))
- preserve transient OAuth discovery HTTP errors ([#1071](https://github.com/modelcontextprotocol/rust-sdk/pull/1071))
- [**breaking**] preserve OAuth discovery transport errors ([#1069](https://github.com/modelcontextprotocol/rust-sdk/pull/1069))
- gate client handler bounds for local ([#1068](https://github.com/modelcontextprotocol/rust-sdk/pull/1068))

### Other

- prepare for stable 3.0 release ([#1073](https://github.com/modelcontextprotocol/rust-sdk/pull/1073))
- RFC 9728 resource is used instead of base url when possible ([#962](https://github.com/modelcontextprotocol/rust-sdk/pull/962))
- [**breaking**] remove deprecated v3 APIs ([#1066](https://github.com/modelcontextprotocol/rust-sdk/pull/1066))

## [3.0.0-beta.4](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.0-beta.3...rmcp-v3.0.0-beta.4) - 2026-07-28

### Fixed

- accept namespaced discovery server information ([#1044](https://github.com/modelcontextprotocol/rust-sdk/pull/1044))

### Other

- *(deps)* update base64 requirement from 0.22 to 0.23 ([#1059](https://github.com/modelcontextprotocol/rust-sdk/pull/1059))
- *(deps)* update jsonwebtoken requirement from 10 to 11 ([#1058](https://github.com/modelcontextprotocol/rust-sdk/pull/1058))

## [3.0.0-beta.3](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.0-beta.2...rmcp-v3.0.0-beta.3) - 2026-07-27

### Fixed

- [**breaking**] reject missing `issuer` in authorization server metadata by default ([#1054](https://github.com/modelcontextprotocol/rust-sdk/pull/1054))
- default to allowing missing `issuer` ([#1051](https://github.com/modelcontextprotocol/rust-sdk/pull/1051))

### Other

- make oauth discovery reactive ([#1052](https://github.com/modelcontextprotocol/rust-sdk/pull/1052))

## [3.0.0-beta.2](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v3.0.0-beta.1...rmcp-v3.0.0-beta.2) - 2026-07-24

### Added

- expose oauth discovery metadata source ([#1041](https://github.com/modelcontextprotocol/rust-sdk/pull/1041))

### Fixed

- [**breaking**] omit resultType for legacy protocol sessions ([#1038](https://github.com/modelcontextprotocol/rust-sdk/pull/1038))

### Other

- declare and check MSRV ([#1034](https://github.com/modelcontextprotocol/rust-sdk/pull/1034))

## [3.0.0-beta.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v2.2.0...rmcp-v3.0.0-beta.1) - 2026-07-23

### Added

- route SEP-2260 associated server requests to the originating SSE stream ([#1029](https://github.com/modelcontextprotocol/rust-sdk/pull/1029))
- [**breaking**] add distributed SSE event store ([#1024](https://github.com/modelcontextprotocol/rust-sdk/pull/1024))
- add client-side TTL-honoring response cache (SEP-2549) ([#1025](https://github.com/modelcontextprotocol/rust-sdk/pull/1025))
- [**breaking**] Implement SEP-2663 Tasks Extension ([#1020](https://github.com/modelcontextprotocol/rust-sdk/pull/1020))
- add subscription listen streams (SEP-2575) ([#1000](https://github.com/modelcontextprotocol/rust-sdk/pull/1000))
- *(auth)* bind DCR client credentials to issuing authorization server (SEP-2352) ([#998](https://github.com/modelcontextprotocol/rust-sdk/pull/998))
- add modern client lifecycle modes (SEP-2575) ([#995](https://github.com/modelcontextprotocol/rust-sdk/pull/995))
- *(auth)* accumulate client-side scopes during step-up authorization ([#888](https://github.com/modelcontextprotocol/rust-sdk/pull/888))
- [**breaking**] add server discovery and negotiation (SEP-2575) ([#973](https://github.com/modelcontextprotocol/rust-sdk/pull/973))
- *(conformance)* add SEP-2243 header validation tool ([#997](https://github.com/modelcontextprotocol/rust-sdk/pull/997))
- [**breaking**] align metadata models with draft schema ([#993](https://github.com/modelcontextprotocol/rust-sdk/pull/993))
- [**breaking**] implement SEP-2549 cache hints ([#889](https://github.com/modelcontextprotocol/rust-sdk/pull/889))
- [**breaking**] add MRTR behavior support (SEP-2322) ([#929](https://github.com/modelcontextprotocol/rust-sdk/pull/929))
- [**breaking**] type Annotations.lastModified as a string ([#956](https://github.com/modelcontextprotocol/rust-sdk/pull/956))
- [**breaking**] add SEP-2243 HTTP standard headers ([#907](https://github.com/modelcontextprotocol/rust-sdk/pull/907))
- relax outputSchema to accept non-object JSON Schema types (SEP-2106) ([#895](https://github.com/modelcontextprotocol/rust-sdk/pull/895))
- [**breaking**] relax tool result structuredContent type (SEP-2106) ([#933](https://github.com/modelcontextprotocol/rust-sdk/pull/933))
- [**breaking**] add MRTR model types (SEP-2322) ([#915](https://github.com/modelcontextprotocol/rust-sdk/pull/915))

### Fixed

- reap completed response send tasks ([#1026](https://github.com/modelcontextprotocol/rust-sdk/pull/1026))
- accept stringified numeric response IDs ([#1021](https://github.com/modelcontextprotocol/rust-sdk/pull/1021))
- re-register after auth server change ([#1011](https://github.com/modelcontextprotocol/rust-sdk/pull/1011))
- .with_stateful_mode -> .with_legacy_session_mode ([#1015](https://github.com/modelcontextprotocol/rust-sdk/pull/1015))
- preserve negotiated progress responses ([#1005](https://github.com/modelcontextprotocol/rust-sdk/pull/1005))
- *(server)* serve draft-version requests statelessly per SEP-2567 ([#999](https://github.com/modelcontextprotocol/rust-sdk/pull/999))
- pass client header conformance ([#1012](https://github.com/modelcontextprotocol/rust-sdk/pull/1012))
- *(auth)* add an SDK path for pre-registered OAuth clients ([#994](https://github.com/modelcontextprotocol/rust-sdk/pull/994))
- *(transport)* cancel in-flight request on stateless streamable-HTTP client disconnect ([#857](https://github.com/modelcontextprotocol/rust-sdk/pull/857)) ([#967](https://github.com/modelcontextprotocol/rust-sdk/pull/967))
- *(auth)* distinguish rejected refresh tokens from transient failures ([#963](https://github.com/modelcontextprotocol/rust-sdk/pull/963))
- *(auth)* validate discovered metadata issuer ([#996](https://github.com/modelcontextprotocol/rust-sdk/pull/996))
- bound streamable HTTP memory usage ([#970](https://github.com/modelcontextprotocol/rust-sdk/pull/970))
- *(streamable-http)* preserve progress in JSON mode ([#990](https://github.com/modelcontextprotocol/rust-sdk/pull/990))
- specify compatible sse-stream version ([#968](https://github.com/modelcontextprotocol/rust-sdk/pull/968))
- flag schema derive on schemars feature ([#966](https://github.com/modelcontextprotocol/rust-sdk/pull/966))

### Other

- refactor OAuth client authorization api ([#1009](https://github.com/modelcontextprotocol/rust-sdk/pull/1009))
- update for 2026-07-28 version ([#1032](https://github.com/modelcontextprotocol/rust-sdk/pull/1032))
- *(deps)* update hmac requirement from 0.12 to 0.13 ([#988](https://github.com/modelcontextprotocol/rust-sdk/pull/988))
- serialize JavaScript dependency install ([#972](https://github.com/modelcontextprotocol/rust-sdk/pull/972))

### Changed

- **BREAKING**: rename `StreamableHttpServerConfig::stateful_mode` to `legacy_session_mode` (and the builder `with_stateful_mode` to `with_legacy_session_mode`) to clarify that the option only affects legacy protocol versions (`< 2026-07-28`); per SEP-2567 the `2026-07-28` draft version is always served statelessly ([#999](https://github.com/modelcontextprotocol/rust-sdk/pull/999))

### Fixed

- use the authorization server issuer as the default `private_key_jwt` audience

## [2.2.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v2.1.0...rmcp-v2.2.0) - 2026-07-08

### Added

- reject auth servers lacking S256 PKCE support ([#955](https://github.com/modelcontextprotocol/rust-sdk/pull/955))

### Fixed

- pass client conformance suite ([#960](https://github.com/modelcontextprotocol/rust-sdk/pull/960))
- don't respond to cancelled requests ([#957](https://github.com/modelcontextprotocol/rust-sdk/pull/957))
- fail orphaned streamable HTTP responses on reinit ([#914](https://github.com/modelcontextprotocol/rust-sdk/pull/914))
- address 2025-11-25 conformance audit findings ([#951](https://github.com/modelcontextprotocol/rust-sdk/pull/951))

## [2.1.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v2.0.0...rmcp-v2.1.0) - 2026-07-02

### Added

- add SEP-414 trace context meta accessors ([#910](https://github.com/modelcontextprotocol/rust-sdk/pull/910))
- add SEP-2575 meta helpers ([#942](https://github.com/modelcontextprotocol/rust-sdk/pull/942))

### Fixed

- *(transport)* make AsyncRwTransport::receive cancel-safe ([#941](https://github.com/modelcontextprotocol/rust-sdk/pull/941)) ([#947](https://github.com/modelcontextprotocol/rust-sdk/pull/947))
- *(auth)* preserve refresh_token when refresh response omits it ([#949](https://github.com/modelcontextprotocol/rust-sdk/pull/949))
- block redirect header leaks ([#936](https://github.com/modelcontextprotocol/rust-sdk/pull/936))
- don't respond to unparsable messages ([#940](https://github.com/modelcontextprotocol/rust-sdk/pull/940))
- negotiate protocol version in handler ([#930](https://github.com/modelcontextprotocol/rust-sdk/pull/930))

## [2.0.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.8.0...rmcp-v2.0.0) - 2026-06-27

[Migration guide](https://github.com/modelcontextprotocol/rust-sdk/discussions/926)

### Added

- [**breaking**] *(rmcp)* add Audio variant to PromptMessageContent ([#865](https://github.com/modelcontextprotocol/rust-sdk/pull/865))
- [**breaking**] align model types with MCP 2025-11-25 spec ([#927](https://github.com/modelcontextprotocol/rust-sdk/pull/927))
- deprecate roots/sampling/logging types ([#923](https://github.com/modelcontextprotocol/rust-sdk/pull/923))

### Fixed

- prevent OAuth resource spoofing ([#937](https://github.com/modelcontextprotocol/rust-sdk/pull/937))
- block oauth metadata ssrf ([#935](https://github.com/modelcontextprotocol/rust-sdk/pull/935))
- prevent streamable HTTP session leak ([#934](https://github.com/modelcontextprotocol/rust-sdk/pull/934))
- fill missing fully qualified syntax in prompt_handler macros ([#866](https://github.com/modelcontextprotocol/rust-sdk/pull/866))

### Other

- consolidate repeated rmcp tests ([#931](https://github.com/modelcontextprotocol/rust-sdk/pull/931))
- align README examples with v2 model API ([#928](https://github.com/modelcontextprotocol/rust-sdk/pull/928))

## [1.8.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.7.0...rmcp-v1.8.0) - 2026-06-22

**Breaking change** — `Peer::peer_info()` now returns `Option<Arc<R::PeerInfo>>`. See the [migration notes](https://github.com/modelcontextprotocol/rust-sdk/releases/tag/rmcp-v1.8.0).

### Added

- standardize resource-not-found error code (SEP-2164) ([#899](https://github.com/modelcontextprotocol/rust-sdk/pull/899))
- validate OAuth authorization response issuer ([#896](https://github.com/modelcontextprotocol/rust-sdk/pull/896))
- specify OIDC application_type during dynamic client registration (SEP-837) ([#883](https://github.com/modelcontextprotocol/rust-sdk/pull/883))
- deprecate roots, sampling, and logging (SEP-2577) ([#884](https://github.com/modelcontextprotocol/rust-sdk/pull/884))

### Fixed

- *(auth)* preserve configured reqwest client ([#917](https://github.com/modelcontextprotocol/rust-sdk/pull/917))
- *(auth)* align OAuth metadata discovery ordering ([#887](https://github.com/modelcontextprotocol/rust-sdk/pull/887))
- align progress timeout token ([#909](https://github.com/modelcontextprotocol/rust-sdk/pull/909))
- *(elicitation)* preserve enumNames through ElicitationSchema serde round-trip ([#905](https://github.com/modelcontextprotocol/rust-sdk/pull/905))
- return tool errors for invalid arguments ([#894](https://github.com/modelcontextprotocol/rust-sdk/pull/894))
- *(auth)* apply offline_access to reauth paths ([#897](https://github.com/modelcontextprotocol/rust-sdk/pull/897))
- update peer info on duplicate initialize ([#862](https://github.com/modelcontextprotocol/rust-sdk/pull/862))
- strip and validate tool outputSchema and inputSchema ([#860](https://github.com/modelcontextprotocol/rust-sdk/pull/860))
- remove unnecessary fields from tools' inputSchema ([#856](https://github.com/modelcontextprotocol/rust-sdk/pull/856))
- reject init header/body version mismatch ([#853](https://github.com/modelcontextprotocol/rust-sdk/pull/853))
- align protocol version negotiation ([#855](https://github.com/modelcontextprotocol/rust-sdk/pull/855))
- accept 200 with empty body in response to notifications in addition to 202 ([#849](https://github.com/modelcontextprotocol/rust-sdk/pull/849))

### Other

- Allow custom HTTP clients for OAuth ([#908](https://github.com/modelcontextprotocol/rust-sdk/pull/908))
- Add progress-aware request timeout reset ([#858](https://github.com/modelcontextprotocol/rust-sdk/pull/858))
- *(server)* document Err vs Ok(CallToolResult::error) visibility contract on ServerHandler::call_tool ([#854](https://github.com/modelcontextprotocol/rust-sdk/pull/854))
- refine mcpmate listing copy ([#885](https://github.com/modelcontextprotocol/rust-sdk/pull/885))
- added jilebi-mcp to the list of built with rmcp ([#861](https://github.com/modelcontextprotocol/rust-sdk/pull/861))

## [1.7.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.6.0...rmcp-v1.7.0) - 2026-05-13

### Added

- add task-based stdio examples ([#839](https://github.com/modelcontextprotocol/rust-sdk/pull/839))

### Fixed

- *(rmcp)* flatten Resource variant of PromptMessageContent ([#843](https://github.com/modelcontextprotocol/rust-sdk/pull/843))
- reply -32700 on stdio parse errors instead of closing ([#833](https://github.com/modelcontextprotocol/rust-sdk/pull/833))

### Other

- *(rmcp)* remove dependency on chrono default features ([#829](https://github.com/modelcontextprotocol/rust-sdk/pull/829))
- Fix/issue 817 idle timeout log level ([#824](https://github.com/modelcontextprotocol/rust-sdk/pull/824))

## [1.6.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.5.0...rmcp-v1.6.0) - 2026-05-01

### Added

- *(http)* log Host/Origin rejections ([#826](https://github.com/modelcontextprotocol/rust-sdk/pull/826))
- *(http)* add Origin header validation ([#823](https://github.com/modelcontextprotocol/rust-sdk/pull/823))
- *(router)* support runtime disabling of tools ([#809](https://github.com/modelcontextprotocol/rust-sdk/pull/809))
- optional session store (resumabillity support) ([#775](https://github.com/modelcontextprotocol/rust-sdk/pull/775))

### Fixed

- add init_timeout for streamable-http sessions ([#811](https://github.com/modelcontextprotocol/rust-sdk/pull/811))
- *(http)* fall back to :authority for HTTP/2 ([#827](https://github.com/modelcontextprotocol/rust-sdk/pull/827))
- *(docs)* use correct Parameters<T> syntax in tool examples ([#814](https://github.com/modelcontextprotocol/rust-sdk/pull/814))

### Other

- add systemprompt-template to Built with rmcp ([#820](https://github.com/modelcontextprotocol/rust-sdk/pull/820))

## [1.5.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.4.0...rmcp-v1.5.0) - 2026-04-16

### Added

- *(transport)* add constructors for non_exhaustive error types ([#806](https://github.com/modelcontextprotocol/rust-sdk/pull/806))
- add 2025-11-25 protocol version support ([#802](https://github.com/modelcontextprotocol/rust-sdk/pull/802))

### Fixed

- treat resource metadata JSON parse failure as soft error ([#810](https://github.com/modelcontextprotocol/rust-sdk/pull/810))
- include http_request_id in request-wise priming event IDs ([#799](https://github.com/modelcontextprotocol/rust-sdk/pull/799))
- *(http)* drain SSE stream for connection reuse ([#790](https://github.com/modelcontextprotocol/rust-sdk/pull/790))
- *(macros)* respect `local` feature in `#[prompt]` macro — omit `+ Send` bound ([#803](https://github.com/modelcontextprotocol/rust-sdk/pull/803))

### Other

- *(deps)* update which requirement from 7 to 8 ([#807](https://github.com/modelcontextprotocol/rust-sdk/pull/807))

## [1.4.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.3.0...rmcp-v1.4.0) - 2026-04-09

### Added

- add Default and constructors to ServerSseMessage ([#794](https://github.com/modelcontextprotocol/rust-sdk/pull/794))
- add meta to elicitation results ([#792](https://github.com/modelcontextprotocol/rust-sdk/pull/792))
- *(macros)* auto-generate get_info and default router ([#785](https://github.com/modelcontextprotocol/rust-sdk/pull/785))
- *(transport)* add which_command for cross-platform executable resolution ([#774](https://github.com/modelcontextprotocol/rust-sdk/pull/774))
- *(auth)* add StoredCredentials::new() constructor ([#778](https://github.com/modelcontextprotocol/rust-sdk/pull/778))

### Fixed

- *(server)* remove initialized notification gate to support Streamable HTTP ([#788](https://github.com/modelcontextprotocol/rust-sdk/pull/788))
- default session keep_alive to 5 minutes ([#780](https://github.com/modelcontextprotocol/rust-sdk/pull/780))
- *(http)* add host check ([#764](https://github.com/modelcontextprotocol/rust-sdk/pull/764))
- exclude local feature from docs.rs build ([#782](https://github.com/modelcontextprotocol/rust-sdk/pull/782))

### Other

- update Rust toolchain to 1.92 ([#797](https://github.com/modelcontextprotocol/rust-sdk/pull/797))
- unify IntoCallToolResult Result impls ([#787](https://github.com/modelcontextprotocol/rust-sdk/pull/787))

## [1.3.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.2.0...rmcp-v1.3.0) - 2026-03-24

### Added

- *(transport)* add Unix domain socket client for streamable HTTP ([#749](https://github.com/modelcontextprotocol/rust-sdk/pull/749))
- *(auth)* implement SEP-2207 OIDC-flavored refresh token guidance ([#676](https://github.com/modelcontextprotocol/rust-sdk/pull/676))
- add configuration for transparent session re-init ([#760](https://github.com/modelcontextprotocol/rust-sdk/pull/760))
- add local feature for !Send tool handler support ([#740](https://github.com/modelcontextprotocol/rust-sdk/pull/740))

### Fixed

- prevent CallToolResult and GetTaskPayloadResult from shadowing CustomResult in untagged enums ([#771](https://github.com/modelcontextprotocol/rust-sdk/pull/771))
- drain in-flight responses on stdin EOF ([#759](https://github.com/modelcontextprotocol/rust-sdk/pull/759))
- remove default type param from StreamableHttpService ([#758](https://github.com/modelcontextprotocol/rust-sdk/pull/758))
- use cfg-gated Send+Sync supertraits to avoid semver break ([#757](https://github.com/modelcontextprotocol/rust-sdk/pull/757))
- *(rmcp)* surface JSON-RPC error bodies on HTTP 4xx responses ([#748](https://github.com/modelcontextprotocol/rust-sdk/pull/748))
- default CallToolResult content to empty vec on missing field ([#752](https://github.com/modelcontextprotocol/rust-sdk/pull/752))
- *(auth)* redact secrets in Debug output for StoredCredentials and StoredAuthorizationState ([#744](https://github.com/modelcontextprotocol/rust-sdk/pull/744))

### Other

- fix all clippy warnings across workspace ([#746](https://github.com/modelcontextprotocol/rust-sdk/pull/746))

## [1.2.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.1.1...rmcp-v1.2.0) - 2026-03-11

### Added

- add missing constructors for non-exhaustive model types ([#739](https://github.com/modelcontextprotocol/rust-sdk/pull/739))
- include granted scopes in OAuth refresh token request ([#731](https://github.com/modelcontextprotocol/rust-sdk/pull/731))

### Fixed

- handle ping requests sent before initialize handshake ([#745](https://github.com/modelcontextprotocol/rust-sdk/pull/745))
- allow deserializing notifications without params field ([#729](https://github.com/modelcontextprotocol/rust-sdk/pull/729))
- *(rmcp-macros)* use re-exported serde_json path in task_handler ([#735](https://github.com/modelcontextprotocol/rust-sdk/pull/735))

### Other

- *(deps)* update jsonwebtoken requirement from 9 to 10 ([#737](https://github.com/modelcontextprotocol/rust-sdk/pull/737))

## [1.1.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.1.0...rmcp-v1.1.1) - 2026-03-09

### Fixed

- accept logging/setLevel and ping before initialized notification ([#730](https://github.com/modelcontextprotocol/rust-sdk/pull/730))
- *(rmcp-macros)* replace deprecated *Param type aliases with *Params ([#727](https://github.com/modelcontextprotocol/rust-sdk/pull/727))

## [1.1.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.0.0...rmcp-v1.1.0) - 2026-03-04

### Added

- implement OAuth 2.0 Client Credentials flow ([#707](https://github.com/modelcontextprotocol/rust-sdk/pull/707))

### Other

- add McpMux to Built with rmcp section ([#717](https://github.com/modelcontextprotocol/rust-sdk/pull/717))

## [1.0.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v1.0.0-alpha...rmcp-v1.0.0) - 2026-03-03

### Fixed

- *(auth)* pass WWW-Authenticate scopes to DCR registration request ([#705](https://github.com/modelcontextprotocol/rust-sdk/pull/705))
- api ergonomics follow-up ([#720](https://github.com/modelcontextprotocol/rust-sdk/pull/720))
- *(streamable-http)* map stale session 401 to status-aware error ([#709](https://github.com/modelcontextprotocol/rust-sdk/pull/709))

## [1.0.0-alpha](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.17.0...rmcp-v1.0.0-alpha) - 2026-03-03

### Added

- docs update ([#718](https://github.com/modelcontextprotocol/rust-sdk/pull/718))
- *(auth)* [**breaking**] support returning extra fields from token exchange ([#700](https://github.com/modelcontextprotocol/rust-sdk/pull/700))

### Fixed

- downgrade logging of message to `TRACE` to avoid spamming logs ([#699](https://github.com/modelcontextprotocol/rust-sdk/pull/699))

### Other

- add #[non_exhaustive] and mutation methods to improve compatibility ([#715](https://github.com/modelcontextprotocol/rust-sdk/pull/715))

## [0.17.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.16.0...rmcp-v0.17.0) - 2026-02-27

### Added

- *(streamable-http)* add json_response option for stateless server mode ([#683](https://github.com/modelcontextprotocol/rust-sdk/pull/683))
- mcp sdk conformance ([#687](https://github.com/modelcontextprotocol/rust-sdk/pull/687))
- add default value support to string, number, and integer schemas ([#686](https://github.com/modelcontextprotocol/rust-sdk/pull/686))
- add trait-based tool declaration ([#677](https://github.com/modelcontextprotocol/rust-sdk/pull/677))
- send and validate MCP-Protocol-Version header ([#675](https://github.com/modelcontextprotocol/rust-sdk/pull/675))

### Fixed

- improve error logging and remove token secret from logs ([#685](https://github.com/modelcontextprotocol/rust-sdk/pull/685))
- refresh token expiry ([#680](https://github.com/modelcontextprotocol/rust-sdk/pull/680))
- gate optional dependencies behind feature flags ([#672](https://github.com/modelcontextprotocol/rust-sdk/pull/672))
- allow empty content in CallToolResult ([#681](https://github.com/modelcontextprotocol/rust-sdk/pull/681))
- *(schema)* remove AddNullable from draft2020_12 settings ([#664](https://github.com/modelcontextprotocol/rust-sdk/pull/664))

### Other

- add prose documentation for core features to meet conformance ([#702](https://github.com/modelcontextprotocol/rust-sdk/pull/702))
- Fix/sse channel replacement conflict ([#682](https://github.com/modelcontextprotocol/rust-sdk/pull/682))
- document session management for streamable HTTP transport ([#674](https://github.com/modelcontextprotocol/rust-sdk/pull/674))

## [0.16.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.15.0...rmcp-v0.16.0) - 2026-02-17

### Added

- add support for custom HTTP headers in StreamableHttpClient ([#655](https://github.com/modelcontextprotocol/rust-sdk/pull/655))
- *(auth)* add token_endpoint_auth_method to OAuthClientConfig ([#648](https://github.com/modelcontextprotocol/rust-sdk/pull/648))

### Fixed

- remove unnecessary doc-cfg ([#661](https://github.com/modelcontextprotocol/rust-sdk/pull/661))
- duplicate meta serialization ([#662](https://github.com/modelcontextprotocol/rust-sdk/pull/662))
- sort list_all() output in ToolRouter and PromptRouter for deterministic ordering ([#665](https://github.com/modelcontextprotocol/rust-sdk/pull/665))
- align task response types with MCP spec ([#658](https://github.com/modelcontextprotocol/rust-sdk/pull/658))

### Other

- upgrade reqwest to 0.13.2 ([#669](https://github.com/modelcontextprotocol/rust-sdk/pull/669))
- include LICENSE in final crate tarball ([#657](https://github.com/modelcontextprotocol/rust-sdk/pull/657))
- *(deps)* update rand requirement from 0.9 to 0.10 ([#650](https://github.com/modelcontextprotocol/rust-sdk/pull/650))
- remove unused axum dependency from server-side-http feature ([#642](https://github.com/modelcontextprotocol/rust-sdk/pull/642))
- 11-25-2025 compliant Auth ([#651](https://github.com/modelcontextprotocol/rust-sdk/pull/651))
- add rudof-mcp to MCP servers list ([#645](https://github.com/modelcontextprotocol/rust-sdk/pull/645))

## [0.15.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.14.0...rmcp-v0.15.0) - 2026-02-10

### Added

- *(elicitation)* add support URL elicitation. SEP-1036 ([#605](https://github.com/modelcontextprotocol/rust-sdk/pull/605))
- enforce SEP-1577 MUST requirements for sampling with tools ([#646](https://github.com/modelcontextprotocol/rust-sdk/pull/646))
- add native-tls as an optional TLS backend ([#631](https://github.com/modelcontextprotocol/rust-sdk/pull/631))
- *(capabilities)* add extensions field for SEP-1724 ([#643](https://github.com/modelcontextprotocol/rust-sdk/pull/643))

### Fixed

- *(tasks)* avoid dropping completed task results during collection ([#639](https://github.com/modelcontextprotocol/rust-sdk/pull/639))
- *(auth)* oauth metadata discovery ([#641](https://github.com/modelcontextprotocol/rust-sdk/pull/641))
- compilation with --no-default-features ([#593](https://github.com/modelcontextprotocol/rust-sdk/pull/593))
- *(tasks)* expose `execution.taskSupport` on tools ([#635](https://github.com/modelcontextprotocol/rust-sdk/pull/635))
- *(tasks)* correct enum variant ordering for deserialization ([#634](https://github.com/modelcontextprotocol/rust-sdk/pull/634))

### Other

- Add optional description field to Implementation struct ([#649](https://github.com/modelcontextprotocol/rust-sdk/pull/649))
- Implement SEP-1577: Sampling With Tools ([#628](https://github.com/modelcontextprotocol/rust-sdk/pull/628))

## [0.14.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.13.0...rmcp-v0.14.0) - 2026-01-23

### Fixed

- *(tasks)* #626 model task capabilities correctly ([#627](https://github.com/modelcontextprotocol/rust-sdk/pull/627))
- don't treat non-success HTTP codes as transport errors ([#618](https://github.com/modelcontextprotocol/rust-sdk/pull/618))

### Other

- show README content on docs.rs ([#583](https://github.com/modelcontextprotocol/rust-sdk/pull/583))
- added hyper-mcp to the list of built with rmcp ([#621](https://github.com/modelcontextprotocol/rust-sdk/pull/621))
- Implement SEP-1319: Decouple Request Payload from RPC Methods ([#617](https://github.com/modelcontextprotocol/rust-sdk/pull/617))

## [0.13.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.12.0...rmcp-v0.13.0) - 2026-01-15

### Added

- provide blanket implementations for ClientHandler and ServerHandler traits ([#609](https://github.com/modelcontextprotocol/rust-sdk/pull/609))
- *(service)* add close() method for graceful connection shutdown ([#588](https://github.com/modelcontextprotocol/rust-sdk/pull/588))
- *(auth)* add StateStore trait for pluggable OAuth state storage ([#614](https://github.com/modelcontextprotocol/rust-sdk/pull/614))
- *(elicitation)* implement SEP-1330 Elicitation Enum Schema Improvements ([#539](https://github.com/modelcontextprotocol/rust-sdk/pull/539))
- *(task)* add task support (SEP-1686) ([#536](https://github.com/modelcontextprotocol/rust-sdk/pull/536))

### Fixed

- use the json rpc error from the initialize response and bubble it up to the client ([#569](https://github.com/modelcontextprotocol/rust-sdk/pull/569))
- *(build)* fix build of the project when no features are selected ([#606](https://github.com/modelcontextprotocol/rust-sdk/pull/606))
- use Semaphore instead of Notify in OneshotTransport to prevent race condition ([#611](https://github.com/modelcontextprotocol/rust-sdk/pull/611))
- add OpenID Connect discovery support per spec-2025-11-25 4.3 ([#598](https://github.com/modelcontextprotocol/rust-sdk/pull/598))
- only try to refresh access tokens if we have a refresh token or an expiry time ([#594](https://github.com/modelcontextprotocol/rust-sdk/pull/594))
- *(docs)* add spreadsheet-mcp to Built with rmcp ([#582](https://github.com/modelcontextprotocol/rust-sdk/pull/582))

### Other

- *(elicitation)* improve enum schema builder, small changes of elicitation builder ([#608](https://github.com/modelcontextprotocol/rust-sdk/pull/608))
- add pre-commit hook for conventional commit verification ([#619](https://github.com/modelcontextprotocol/rust-sdk/pull/619))
- clean up optional dependencies ([#546](https://github.com/modelcontextprotocol/rust-sdk/pull/546))
- re-export ServerSseMessage from session module ([#612](https://github.com/modelcontextprotocol/rust-sdk/pull/612))
- Implement SEP-1699: Support SSE Polling via Server-Side Disconnect ([#604](https://github.com/modelcontextprotocol/rust-sdk/pull/604))
- update README external links ([#603](https://github.com/modelcontextprotocol/rust-sdk/pull/603))
- clarity and formatting ([#602](https://github.com/modelcontextprotocol/rust-sdk/pull/602))
- Add optional icons field to RawResourceTemplate ([#589](https://github.com/modelcontextprotocol/rust-sdk/pull/589))

## [0.12.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.11.0...rmcp-v0.12.0) - 2025-12-18

### Added

- add support for custom requests ([#590](https://github.com/modelcontextprotocol/rust-sdk/pull/590))
- add support for custom server notifications ([#580](https://github.com/modelcontextprotocol/rust-sdk/pull/580))

### Fixed

- update process-wrap to v9.0 ([#586](https://github.com/modelcontextprotocol/rust-sdk/pull/586))
- *(oauth)* rfc8414 should judement the response_types ([#485](https://github.com/modelcontextprotocol/rust-sdk/pull/485))

### Other

- Add SEP-991 (CIMD) support for URL-based client IDs ([#570](https://github.com/modelcontextprotocol/rust-sdk/pull/570))
- merge cached_schema_for_type into schema_for_type ([#581](https://github.com/modelcontextprotocol/rust-sdk/pull/581))
- Add NexusCore MCP to project list ([#573](https://github.com/modelcontextprotocol/rust-sdk/pull/573))
- *(deps)* update darling requirement from 0.21 to 0.23 ([#574](https://github.com/modelcontextprotocol/rust-sdk/pull/574))

## [0.11.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.10.0...rmcp-v0.11.0) - 2025-12-08

### Added

- *(meta)* add _meta field to prompts, resources and paginated result ([#558](https://github.com/modelcontextprotocol/rust-sdk/pull/558))
- [**breaking**] remove SSE transport support ([#562](https://github.com/modelcontextprotocol/rust-sdk/pull/562))

### Fixed

- *(streamable-http)* gracefully shutdown while client connected ([#494](https://github.com/modelcontextprotocol/rust-sdk/pull/494))

### Other

- Implements outputSchema validation ([#566](https://github.com/modelcontextprotocol/rust-sdk/pull/566))
- add video-transcriber-mcp-rs to projects built with rmcp ([#565](https://github.com/modelcontextprotocol/rust-sdk/pull/565))

## [0.10.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.9.1...rmcp-v0.10.0) - 2025-12-01

### Added

- add support for custom client notifications ([#556](https://github.com/modelcontextprotocol/rust-sdk/pull/556))

### Other

- replace paste with pastey for macros feature ([#564](https://github.com/modelcontextprotocol/rust-sdk/pull/564))

## [0.9.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.9.0...rmcp-v0.9.1) - 2025-11-24

### Added

- *(streamable-http)* support both SSE and JSON response formats ([#540](https://github.com/modelcontextprotocol/rust-sdk/pull/540))

### Fixed

- don't block on creating the SSE stream ([#553](https://github.com/modelcontextprotocol/rust-sdk/pull/553))
- *(shemars)* use JSON Schema 2020-12 as Default Dialect ([#549](https://github.com/modelcontextprotocol/rust-sdk/pull/549))
- *(oauth)* let OAuth discovery skip to next well-known URL candidate on JSON parse error. ([#545](https://github.com/modelcontextprotocol/rust-sdk/pull/545))

### Other

- Implementation of SEP-986: Specify Format for Tool Names ([#551](https://github.com/modelcontextprotocol/rust-sdk/pull/551))

## [0.9.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.8.5...rmcp-v0.9.0) - 2025-11-17

### Added

- *(auth)* implement CredentialStore trait ([#542](https://github.com/modelcontextprotocol/rust-sdk/pull/542))
- *(tool)* add _meta to tool definitions ([#534](https://github.com/modelcontextprotocol/rust-sdk/pull/534))

## [0.8.5](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.8.4...rmcp-v0.8.5) - 2025-11-05

### Fixed

- *(oauth)* respect oauth-protected-resource discovery ([#511](https://github.com/modelcontextprotocol/rust-sdk/pull/511))

## [0.8.4](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.8.3...rmcp-v0.8.4) - 2025-11-04

### Fixed

- *(oauth)* fix oauth credential refresh ([#509](https://github.com/modelcontextprotocol/rust-sdk/pull/509))
- do not manually construct fallback authorization metadata ([#507](https://github.com/modelcontextprotocol/rust-sdk/pull/507))
- *(doc)* add stakpak-agent to Built with rmcp section ([#500](https://github.com/modelcontextprotocol/rust-sdk/pull/500))

## [0.8.3](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.8.2...rmcp-v0.8.3) - 2025-10-22

### Fixed

- accept 204 in addition to 202 on initialize ([#497](https://github.com/modelcontextprotocol/rust-sdk/pull/497))

## [0.8.2](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.8.1...rmcp-v0.8.2) - 2025-10-21

### Added

- add type-safe elicitation schema support ([#465](https://github.com/modelcontextprotocol/rust-sdk/pull/465)) ([#466](https://github.com/modelcontextprotocol/rust-sdk/pull/466))
- *(SEP-973)* following change Icon.sizes from string to string array ([#479](https://github.com/modelcontextprotocol/rust-sdk/pull/479))

### Fixed

- *(oauth)* three oauth discovery and registration issues ([#489](https://github.com/modelcontextprotocol/rust-sdk/pull/489))
- *(oauth)* dynamic client registration should be optional ([#463](https://github.com/modelcontextprotocol/rust-sdk/pull/463))
- *(sse-client)* consume control frames; refresh message endpoint ([#448](https://github.com/modelcontextprotocol/rust-sdk/pull/448))

### Other

- Streamable HTTP: drain SSE frames until the initialize response, ignoring early notifications to prevent handshake timeouts ([#467](https://github.com/modelcontextprotocol/rust-sdk/pull/467))
- bump crate version in README.md ([#471](https://github.com/modelcontextprotocol/rust-sdk/pull/471))
- *(macro)* fix visibility attribute's usage of handler macro ([#481](https://github.com/modelcontextprotocol/rust-sdk/pull/481))

## [0.8.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.8.0...rmcp-v0.8.1) - 2025-10-07

### Fixed

- *(oauth)* pass bearer token to all streamable http requests ([#476](https://github.com/modelcontextprotocol/rust-sdk/pull/476))
- fix spellcheck on intentional typo in CHANGELOG ([#470](https://github.com/modelcontextprotocol/rust-sdk/pull/470))

## [0.8.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.7.0...rmcp-v0.8.0) - 2025-10-04

### Added

- allow clients to override client_name ([#469](https://github.com/modelcontextprotocol/rust-sdk/pull/469))

### Fixed

- *(oauth)* support suffixed and prefixed well-known paths ([#459](https://github.com/modelcontextprotocol/rust-sdk/pull/459))
- generate default schema for tools with no params ([#446](https://github.com/modelcontextprotocol/rust-sdk/pull/446))

### Other

- bump to rust 1.90.0 ([#453](https://github.com/modelcontextprotocol/rust-sdk/pull/453))

## [0.7.0](https://github.com/modelcontextprotocol/rust-sdk/compare/83ce13c331d7803d142e7fd9bf612ae41a917bf0...rmcp-v0.7.0) - 2025-09-24

### Fixed

- return auth errors ([#451](https://github.com/modelcontextprotocol/rust-sdk/pull/451))
- *(oauth)* do not treat empty secret as valid for public clients ([#443](https://github.com/modelcontextprotocol/rust-sdk/pull/443))
- *(clippy)* add doc comment for generated tool attr fn ([#439](https://github.com/modelcontextprotocol/rust-sdk/pull/439))
- *(oauth)* require CSRF token as part of the OAuth authorization flow. ([#435](https://github.com/modelcontextprotocol/rust-sdk/pull/435))
- *(macros)* support #[doc = include_str!(...)] for macros ([#444](https://github.com/modelcontextprotocol/rust-sdk/pull/444))

### Other

- *(root)* Add Terminator to Built with rmcp section ([#437](https://github.com/modelcontextprotocol/rust-sdk/pull/437))
- Non-empty paths in OAuth2 Authorization Server Metadata URLs ([#441](https://github.com/modelcontextprotocol/rust-sdk/pull/441))

## [0.6.4](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.6.3...83ce13c331d7803d142e7fd9bf612ae41a917bf0) - 2025-09-11

### Added

- *(SEP-973)* add support for icons and websiteUrl across relevant types ([#432](https://github.com/modelcontextprotocol/rust-sdk/pull/432))
- implement context-aware completion (MCP 2025-06-18) ([#396](https://github.com/modelcontextprotocol/rust-sdk/pull/396))
- add `title` field for data types ([#410](https://github.com/modelcontextprotocol/rust-sdk/pull/410))

### Fixed

- crates/rmcp/src/handler/client/progress.rs XXXXXX -> dispatcher ([#429](https://github.com/modelcontextprotocol/rust-sdk/pull/429))
- build issue due to missing struct field ([#427](https://github.com/modelcontextprotocol/rust-sdk/pull/427))
- generate simple {} schema for tools with no parameters ([#425](https://github.com/modelcontextprotocol/rust-sdk/pull/425))

### Other

- Skip notification in initialization handshake ([#421](https://github.com/modelcontextprotocol/rust-sdk/pull/421))
- add nvim-mcp project built by rmcp ([#422](https://github.com/modelcontextprotocol/rust-sdk/pull/422))

## [0.6.3](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.6.2...rmcp-v0.6.3) - 2025-09-04

### Fixed

- change JSON-RPC request ID type from u32 to i64 ([#416](https://github.com/modelcontextprotocol/rust-sdk/pull/416))

## [0.6.2](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.6.1...rmcp-v0.6.2) - 2025-09-04

### Added

- *(rmcp)* add optional _meta to CallToolResult, EmbeddedResource, and ResourceContents ([#386](https://github.com/modelcontextprotocol/rust-sdk/pull/386))

### Fixed

- resolve compatibility issues with servers sending LSP notifications ([#413](https://github.com/modelcontextprotocol/rust-sdk/pull/413))
- remove batched json rpc  support ([#408](https://github.com/modelcontextprotocol/rust-sdk/pull/408))
- transport-streamable-http-server depends on transport-worker ([#405](https://github.com/modelcontextprotocol/rust-sdk/pull/405))
- *(typo)* correct typo in error message for transport cancellation and field. ([#404](https://github.com/modelcontextprotocol/rust-sdk/pull/404))

### Other

- Spec conformance: meta support and spec updates ([#415](https://github.com/modelcontextprotocol/rust-sdk/pull/415))
- add the rmcp-openapi and rmcp-actix-web related projects ([#406](https://github.com/modelcontextprotocol/rust-sdk/pull/406))

## [0.6.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.6.0...rmcp-v0.6.1) - 2025-08-29

### Added

- *(rmcp)* add authorization header support for the streamable http client ([#390](https://github.com/modelcontextprotocol/rust-sdk/pull/390))
- *(model)* add helpers to build enum from concrete values ([#393](https://github.com/modelcontextprotocol/rust-sdk/pull/393))
- *(model)* expose client method name ([#391](https://github.com/modelcontextprotocol/rust-sdk/pull/391))
- add resource_link support to tools and prompts ([#381](https://github.com/modelcontextprotocol/rust-sdk/pull/381))
- Add prompt support ([#351](https://github.com/modelcontextprotocol/rust-sdk/pull/351))
- include reqwest in transport-streamble-http-client feature ([#376](https://github.com/modelcontextprotocol/rust-sdk/pull/376))

### Fixed

- *(auth)* url parse is not correct ([#402](https://github.com/modelcontextprotocol/rust-sdk/pull/402))
- *(readme)* missing use declarations, more accurate server instructions ([#399](https://github.com/modelcontextprotocol/rust-sdk/pull/399))
- enhance transport graceful shutdown with proper writer closure ([#392](https://github.com/modelcontextprotocol/rust-sdk/pull/392))
- *(macros)* Allow macros to work even if Future is not in scope ([#385](https://github.com/modelcontextprotocol/rust-sdk/pull/385))

### Other

- simplify remove_route method signature ([#401](https://github.com/modelcontextprotocol/rust-sdk/pull/401))

## [0.6.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.5.0...rmcp-v0.6.0) - 2025-08-19

### Added

- Add MCP Elicitation support ([#332](https://github.com/modelcontextprotocol/rust-sdk/pull/332))
- keep internal error in worker's quit reason ([#372](https://github.com/modelcontextprotocol/rust-sdk/pull/372))

### Fixed

- match shape of the calltoolresult schema ([#377](https://github.com/modelcontextprotocol/rust-sdk/pull/377))
- make stdio shutdown more graceful ([#364](https://github.com/modelcontextprotocol/rust-sdk/pull/364))
- *(tool)* remove unnecessary schema validation ([#375](https://github.com/modelcontextprotocol/rust-sdk/pull/375))
- *(rmcp)* return serialized json with structured content ([#368](https://github.com/modelcontextprotocol/rust-sdk/pull/368))

### Other

- add related project rustfs-mcp ([#378](https://github.com/modelcontextprotocol/rust-sdk/pull/378))
- *(streamable)* add document for extracting http info ([#373](https://github.com/modelcontextprotocol/rust-sdk/pull/373))

## [0.5.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.4.1...rmcp-v0.5.0) - 2025-08-07

### Fixed

- correct numeric types in progress notifications ([#361](https://github.com/modelcontextprotocol/rust-sdk/pull/361))

## [0.4.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.4.0...rmcp-v0.4.1) - 2025-08-07

### Fixed

- *(rmcp)* allow both content and structured content ([#359](https://github.com/modelcontextprotocol/rust-sdk/pull/359))

## [0.4.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.3.2...rmcp-v0.4.0) - 2025-08-05

### Added

- [**breaking**] Add support for `Tool.outputSchema` and `CallToolResult.structuredContent` ([#316](https://github.com/modelcontextprotocol/rust-sdk/pull/316))

### Fixed

- don't wrap errors in streamable http auth client ([#353](https://github.com/modelcontextprotocol/rust-sdk/pull/353))
- *(prompt)* remove unused code ([#343](https://github.com/modelcontextprotocol/rust-sdk/pull/343))

### Other

- README.md codeblock terminator ([#348](https://github.com/modelcontextprotocol/rust-sdk/pull/348))

## [0.3.2](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.3.1...rmcp-v0.3.2) - 2025-07-30

### Fixed

- *(capabilities)* do not serialize None as null for `list_changed` ([#341](https://github.com/modelcontextprotocol/rust-sdk/pull/341))
- *(Transport)* close oneshot transport on error ([#340](https://github.com/modelcontextprotocol/rust-sdk/pull/340))
- *(oauth)* expose OAuthTokenResponse publicly ([#335](https://github.com/modelcontextprotocol/rust-sdk/pull/335))

## [0.3.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.3.0...rmcp-v0.3.1) - 2025-07-29

### Fixed

- use mimeType instead of mime_type for MCP specification compliance ([#339](https://github.com/modelcontextprotocol/rust-sdk/pull/339))
- return a 405 for GET and DELETE if stateful_mode=false ([#331](https://github.com/modelcontextprotocol/rust-sdk/pull/331))
- propagate tracing spans when spawning new tokio tasks ([#334](https://github.com/modelcontextprotocol/rust-sdk/pull/334))
- Explicitly added client_id as an extra parameter causes bad token requests ([#322](https://github.com/modelcontextprotocol/rust-sdk/pull/322))

### Other

- Fix formatting in crate descriptions in README.md ([#333](https://github.com/modelcontextprotocol/rust-sdk/pull/333))

## [0.3.0](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.2.1...rmcp-v0.3.0) - 2025-07-15

### Added

- unified error type ([#308](https://github.com/modelcontextprotocol/rust-sdk/pull/308))
- *(transport)* add builder & expose child stderr ([#305](https://github.com/modelcontextprotocol/rust-sdk/pull/305))

### Other

- *(deps)* update schemars requirement from 0.8 to 1.0 ([#258](https://github.com/modelcontextprotocol/rust-sdk/pull/258))
- *(rmcp)* bump rmcp-macros version to match ([#311](https://github.com/modelcontextprotocol/rust-sdk/pull/311))
- fix packages used for server example ([#309](https://github.com/modelcontextprotocol/rust-sdk/pull/309))
- *(deps)* update darling requirement from 0.20 to 0.21 ([#318](https://github.com/modelcontextprotocol/rust-sdk/pull/318))

## [0.2.1](https://github.com/modelcontextprotocol/rust-sdk/compare/rmcp-v0.2.0...rmcp-v0.2.1) - 2025-07-03

### Other

- *(docs)* Minor README updates ([#301](https://github.com/modelcontextprotocol/rust-sdk/pull/301))

## [0.2.0](https://github.com/modelcontextprotocol/rust-sdk/releases/tag/rmcp-v0.2.0) - 2025-07-02

### Added

- mark boxed http body as sync ([#291](https://github.com/modelcontextprotocol/rust-sdk/pull/291))
- add progress notification handling and related structures ([#282](https://github.com/modelcontextprotocol/rust-sdk/pull/282))
- allow failable service creation in streamable HTTP tower service ([#244](https://github.com/modelcontextprotocol/rust-sdk/pull/244))
- provide more context information ([#236](https://github.com/modelcontextprotocol/rust-sdk/pull/236))
- stateless mode of streamable http client ([#233](https://github.com/modelcontextprotocol/rust-sdk/pull/233))
- add cancellation_token method to `RunningService` ([#218](https://github.com/modelcontextprotocol/rust-sdk/pull/218))
- better http server support ([#199](https://github.com/modelcontextprotocol/rust-sdk/pull/199))
- throw initialize error detail ([#192](https://github.com/modelcontextprotocol/rust-sdk/pull/192))
- sse client optionally skip the endpoint event ([#187](https://github.com/modelcontextprotocol/rust-sdk/pull/187))
- *(server)* add annotation to tool macro ([#184](https://github.com/modelcontextprotocol/rust-sdk/pull/184))
- *(model)* add json schema generation support for all model types ([#176](https://github.com/modelcontextprotocol/rust-sdk/pull/176))
- *(openapi)* add OpenAPI v3 compatibility and test for nullable field schema workaround ([#135](https://github.com/modelcontextprotocol/rust-sdk/pull/135)) ([#137](https://github.com/modelcontextprotocol/rust-sdk/pull/137))
- *(extension)* extract http request part into rmcp extension ([#163](https://github.com/modelcontextprotocol/rust-sdk/pull/163))
- *(transport)* support streamable http server ([#152](https://github.com/modelcontextprotocol/rust-sdk/pull/152))
- *(oauth)* fixes + cache client credentials ([#157](https://github.com/modelcontextprotocol/rust-sdk/pull/157))
- allow use of reqwest without ring provider ([#155](https://github.com/modelcontextprotocol/rust-sdk/pull/155))
- extensions to context ([#102](https://github.com/modelcontextprotocol/rust-sdk/pull/102))
- revision-2025-03-26 without streamable http ([#84](https://github.com/modelcontextprotocol/rust-sdk/pull/84))
- *(tool)* allow tool call return a serializable value in json format ([#75](https://github.com/modelcontextprotocol/rust-sdk/pull/75)) ([#78](https://github.com/modelcontextprotocol/rust-sdk/pull/78))
- Sse server auto ping ([#74](https://github.com/modelcontextprotocol/rust-sdk/pull/74))
- *(transport)* Sse client transport trait ([#67](https://github.com/modelcontextprotocol/rust-sdk/pull/67))
- *(rmcp-macro)* generate description from docs ([#141](https://github.com/modelcontextprotocol/rust-sdk/pull/141))

### Fixed

- let users decide what to wrap in child process command ([#279](https://github.com/modelcontextprotocol/rust-sdk/pull/279))
- cancellable initialization process ([#280](https://github.com/modelcontextprotocol/rust-sdk/pull/280))
- inject part into extension when handing init req ([#275](https://github.com/modelcontextprotocol/rust-sdk/pull/275))
- streamable http server close request channel on response([#266](https://github.com/modelcontextprotocol/rust-sdk/pull/266)) ([#270](https://github.com/modelcontextprotocol/rust-sdk/pull/270))
- streamable http client close on response ([#268](https://github.com/modelcontextprotocol/rust-sdk/pull/268))
- expose TokioChildWrapper::id() in TokioChildProcess and TokioChildProcessOut ([#254](https://github.com/modelcontextprotocol/rust-sdk/pull/254))
- add compatibility handling for non-standard notifications in async_rw ([#247](https://github.com/modelcontextprotocol/rust-sdk/pull/247))
- allow SSE server router to be nested ([#240](https://github.com/modelcontextprotocol/rust-sdk/pull/240))
- error for status in post method of streamable http client ([#238](https://github.com/modelcontextprotocol/rust-sdk/pull/238))
- disable wasmbind in chrono for wasm32-unknown-unknown ([#234](https://github.com/modelcontextprotocol/rust-sdk/pull/234))
- *(examples)* add clients in examples's readme ([#225](https://github.com/modelcontextprotocol/rust-sdk/pull/225))
- generic ServerHandler ([#223](https://github.com/modelcontextprotocol/rust-sdk/pull/223))
- comment error ([#215](https://github.com/modelcontextprotocol/rust-sdk/pull/215))
- resolve the server 406 error in API calls ([#203](https://github.com/modelcontextprotocol/rust-sdk/pull/203))
- sse endpoint build follow js's `new URL(url, base)` ([#197](https://github.com/modelcontextprotocol/rust-sdk/pull/197))
- more friendly interface to get service error ([#190](https://github.com/modelcontextprotocol/rust-sdk/pull/190))
- cleanup zombie processes for child process client ([#156](https://github.com/modelcontextprotocol/rust-sdk/pull/156))
- *(schemar)* use self-defined settings ([#180](https://github.com/modelcontextprotocol/rust-sdk/pull/180))
- *(transport-sse-server)* cleanup on connection drop ([#165](https://github.com/modelcontextprotocol/rust-sdk/pull/165))
- *(test)* skip serialize tool's annotation if empty ([#160](https://github.com/modelcontextprotocol/rust-sdk/pull/160))
- fix resource leak ([#136](https://github.com/modelcontextprotocol/rust-sdk/pull/136))
- *(handler)* do call handler methods when initialize server ([#118](https://github.com/modelcontextprotocol/rust-sdk/pull/118))
- *(server)* schemars compilation errors ([#104](https://github.com/modelcontextprotocol/rust-sdk/pull/104))
- *(test)* fix test introduced by #97 ([#101](https://github.com/modelcontextprotocol/rust-sdk/pull/101))
- *(macro)* add generics marco types support ([#98](https://github.com/modelcontextprotocol/rust-sdk/pull/98))
- *(typo)* nit language corrections ([#90](https://github.com/modelcontextprotocol/rust-sdk/pull/90))
- *(typo)* s/marcos/macros/ ([#85](https://github.com/modelcontextprotocol/rust-sdk/pull/85))
- *(client)* add error enum while deal client info ([#76](https://github.com/modelcontextprotocol/rust-sdk/pull/76))
- *(notification)* fix wrongly error report in notification ([#70](https://github.com/modelcontextprotocol/rust-sdk/pull/70))
- *(test)* fix tool deserialization error ([#68](https://github.com/modelcontextprotocol/rust-sdk/pull/68))
- *(server)* add error enum while deal server info ([#51](https://github.com/modelcontextprotocol/rust-sdk/pull/51))
- *(rmcp-macros)* fix extract_doc_line code ([#142](https://github.com/modelcontextprotocol/rust-sdk/pull/142))
- *(macros)* add error deal ([#109](https://github.com/modelcontextprotocol/rust-sdk/pull/109))

### Other

- add simpling example and test ([#289](https://github.com/modelcontextprotocol/rust-sdk/pull/289))
- add update for test_message_schema ([#286](https://github.com/modelcontextprotocol/rust-sdk/pull/286))
- add notion clear in model.rs ([#284](https://github.com/modelcontextprotocol/rust-sdk/pull/284))
- cov settings, and fix several building warnings ([#281](https://github.com/modelcontextprotocol/rust-sdk/pull/281))
- refactor tool macros and router implementation ([#261](https://github.com/modelcontextprotocol/rust-sdk/pull/261))
- fix regression in URL joining ([#265](https://github.com/modelcontextprotocol/rust-sdk/pull/265))
- remove erroneous definitions_path  ([#264](https://github.com/modelcontextprotocol/rust-sdk/pull/264))
- allow using a TokioCommandWrap for TokioChildProcess::new closes #243 ([#245](https://github.com/modelcontextprotocol/rust-sdk/pull/245))
- Fix typo ([#249](https://github.com/modelcontextprotocol/rust-sdk/pull/249))
- provide http server as tower service ([#228](https://github.com/modelcontextprotocol/rust-sdk/pull/228))
- *(deps)* update sse-stream requirement from 0.1.4 to 0.2.0 ([#230](https://github.com/modelcontextprotocol/rust-sdk/pull/230))
- Server info is only retrieved once during initialization ([#214](https://github.com/modelcontextprotocol/rust-sdk/pull/214))
- *(deps)* update base64 requirement from 0.21 to 0.22 ([#209](https://github.com/modelcontextprotocol/rust-sdk/pull/209))
- revert badge ([#202](https://github.com/modelcontextprotocol/rust-sdk/pull/202))
- use hierarchical readme for publishing ([#198](https://github.com/modelcontextprotocol/rust-sdk/pull/198))
- Ci/coverage badge ([#191](https://github.com/modelcontextprotocol/rust-sdk/pull/191))
- fix error introduced by merge, and reorganize feature ([#185](https://github.com/modelcontextprotocol/rust-sdk/pull/185))
- Transport trait and worker transport, and streamable http client with those new features. ([#167](https://github.com/modelcontextprotocol/rust-sdk/pull/167))
- add oauth2 support ([#130](https://github.com/modelcontextprotocol/rust-sdk/pull/130))
- remove un-used tower.rs ([#125](https://github.com/modelcontextprotocol/rust-sdk/pull/125))
- update calculator example description ([#115](https://github.com/modelcontextprotocol/rust-sdk/pull/115))
- fix the url ([#120](https://github.com/modelcontextprotocol/rust-sdk/pull/120))
- add a simple chat client for example ([#119](https://github.com/modelcontextprotocol/rust-sdk/pull/119))
- add an overview to `rmcp/src/lib.rs` ([#116](https://github.com/modelcontextprotocol/rust-sdk/pull/116))
- *(context)* test context request handling and refactor for reusable client-server tests ([#97](https://github.com/modelcontextprotocol/rust-sdk/pull/97))
- *(logging)* Add tests for logging  ([#96](https://github.com/modelcontextprotocol/rust-sdk/pull/96))
- Adopt Devcontainer for Development Environment ([#81](https://github.com/modelcontextprotocol/rust-sdk/pull/81))
- fix typos ([#79](https://github.com/modelcontextprotocol/rust-sdk/pull/79))
- format and fix typo ([#72](https://github.com/modelcontextprotocol/rust-sdk/pull/72))
- add documentation generation job ([#59](https://github.com/modelcontextprotocol/rust-sdk/pull/59))
- add test with js server ([#65](https://github.com/modelcontextprotocol/rust-sdk/pull/65))
- fmt the project ([#54](https://github.com/modelcontextprotocol/rust-sdk/pull/54))
- *(sse_server)* separate router and server startup ([#52](https://github.com/modelcontextprotocol/rust-sdk/pull/52))
- fix broken link ([#53](https://github.com/modelcontextprotocol/rust-sdk/pull/53))
- fix the branch name for git dependency ([#46](https://github.com/modelcontextprotocol/rust-sdk/pull/46))
- Move whole rmcp crate to official rust sdk ([#44](https://github.com/modelcontextprotocol/rust-sdk/pull/44))
- Initial commit
- add spell check ([#82](https://github.com/modelcontextprotocol/rust-sdk/pull/82))

## [0.1.5](https://github.com/4t145/rmcp/compare/release-0.1.4...release-0.1.5) - 2025-03-24

### Added

- *(transport)* add an SSE server transport ([#27](https://github.com/4t145/rmcp/issues/27))

### Fixed

- fix interoperability with the Python and TypeScript SDKs ([#32](https://github.com/4t145/rmcp/issues/32), [#31](https://github.com/4t145/rmcp/issues/31))
- restore SSE client connections to Python servers ([#26](https://github.com/4t145/rmcp/issues/26))

### Other

- add a WebSocket transport example ([#28](https://github.com/4t145/rmcp/issues/28))

## [0.1.4](https://github.com/4t145/rmcp/compare/release-0.1.3...release-0.1.4) - 2025-03-21

### Added

- simplify service startup and add helpers for listing all results
- *(transport)* allow a custom HTTP client for SSE

### Fixed

- correct the resource template type and generate schemas for complex types ([#19](https://github.com/4t145/rmcp/issues/19))

### Other

- add a Chinese README, an HTTP upgrade example and an Everything server example ([#13](https://github.com/4t145/rmcp/pull/13))

## [0.1.3](https://github.com/4t145/rmcp/compare/release-0.1.2...release-0.1.3) - 2025-03-20

### Added

- add timeouts for individual requests and the SSE client
- add capability builders and Tower service support for handlers
- add helpers for constructing `JsonObject` values
- *(macros)* include `tool_box` in the `tool` macro

### Changed

- return empty lists by default from list handlers
- box services to simplify service management

## [0.1.2](https://github.com/4t145/rmcp/compare/release-0.1.1...release-0.1.2) - 2025-03-18

### Added

- add a TCP transport example ([#2](https://github.com/4t145/rmcp/pull/2))

### Changed

- simplify the transport interface and rewrite the child process transport ([#3](https://github.com/4t145/rmcp/pull/3))
- simplify access to peer information ([#4](https://github.com/4t145/rmcp/pull/4))

## [0.1.1](https://github.com/4t145/rmcp/compare/release-0.1.0...release-0.1.1) - 2025-03-16

### Other

- include the README in the published crate

## [0.1.0](https://crates.io/crates/rmcp/0.1.0) - 2025-03-16

### Added

- initial release of `rmcp` and `rmcp-macros` (later yanked)
