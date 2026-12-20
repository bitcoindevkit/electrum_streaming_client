# Changelog

All notable changes to this project can be found here and in each release's git tag and can be viewed with `git tag -ln100 "v*"`.

Contributors do not need to change this file but do need to add changelog details in their PR descriptions. The person making the next release will collect changelog details from included PRs and edit this file prior to each release.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [v0.5.0]

### Added

- feat: add Electrum protocol v1.6 support with `ServerVersion`, `BroadcastPackage`, `GetMempoolInfo` and `EstimateFee::mode`; `blockchain.block.headers` responses accept both the pre-1.6 and v1.6 formats [#18](https://github.com/bitcoindevkit/electrum_streaming_client/pull/18)
- feat: add `BroadcastPackageVerbose` rpc method [#30](https://github.com/bitcoindevkit/electrum_streaming_client/pull/30)
- feat: add Frigate silent payments methods `SpSubscribe` and `SpUnsubscribe` behind the `frigate` feature, supporting Frigate up to v1.6.1 [#16](https://github.com/bitcoindevkit/electrum_streaming_client/pull/16) [#85](https://github.com/bitcoindevkit/electrum_streaming_client/pull/85)
- feat: add authorization support via `set_authorization` on the async and blocking clients [#28](https://github.com/bitcoindevkit/electrum_streaming_client/pull/28)
- feat: add `Serialize` to all `response` types [#90](https://github.com/bitcoindevkit/electrum_streaming_client/pull/90)
- feat(io): add a sans-io codec with `io::Decoder` and `io::encode` [#97](https://github.com/bitcoindevkit/electrum_streaming_client/pull/97)

### Fixed

- fix!: preserve signed electrum unconfirmed balance by changing `GetBalanceResp::unconfirmed` to `SignedAmount` [#17](https://github.com/bitcoindevkit/electrum_streaming_client/pull/17)
- fix: round fee rates instead of truncating them when decoding [#90](https://github.com/bitcoindevkit/electrum_streaming_client/pull/90)
- fix(io): return `UnexpectedEof` from `ReadStreamer` on a truncated line instead of panicking [#97](https://github.com/bitcoindevkit/electrum_streaming_client/pull/97)
- fix(client): flush after each request or batch [#97](https://github.com/bitcoindevkit/electrum_streaming_client/pull/97)

### Changed

- refactor!: unify `PendingRequest` and `BatchRequest` for the async and blocking clients; rename `State` to `RequestTracker` (no longer generic), `SatisfiedRequest` to `CompletedRequest`, `ErroredRequest` to `FailedRequest`, `RawNotificationOrResponse` to `RawIncoming`, `MaybeBatch` to `RawOneOrMany` and `process_incoming` to `handle_incoming`; move the async and blocking channel aliases to the `client` module [#10](https://github.com/bitcoindevkit/electrum_streaming_client/pull/10)
- feat!: add `EstimateFee::mode` [#18](https://github.com/bitcoindevkit/electrum_streaming_client/pull/18)
- feat!: add `ServerFeatures::silent_payments` [#85](https://github.com/bitcoindevkit/electrum_streaming_client/pull/85)
- feat!: carry `Command` in the request sender and send-error aliases, so direct channel users must wrap requests in `Command::Request`, and add `RawRequest::authorization` [#28](https://github.com/bitcoindevkit/electrum_streaming_client/pull/28)
- refactor(io)!: remove `blocking_write`, `async_write` and `tokio_write` in favor of `io::encode` and `write_all` [#97](https://github.com/bitcoindevkit/electrum_streaming_client/pull/97)
- feat(io): `ReadStreamer` skips blank lines and continues after reporting malformed lines [#97](https://github.com/bitcoindevkit/electrum_streaming_client/pull/97)
- chore!: bump MSRV to 1.75 [#31](https://github.com/bitcoindevkit/electrum_streaming_client/pull/31)
- fix(deps): raise minimum `serde_json` to `1.0.157` [#101](https://github.com/bitcoindevkit/electrum_streaming_client/pull/101)

[v0.5.0]: https://github.com/bitcoindevkit/electrum_streaming_client/releases/tag/v0.5.0
