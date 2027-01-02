# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking

- **A JWKS key source with a refresh interval outside 1 second to one year, or a cache TTL longer than one year, is refused with a configuration error** (#519). `refresh_interval_secs` of 0 made the JWKS refresh task panic so keys were never refreshed, and a huge `cache_ttl_secs` crashed the broker at startup when the cache expiry was computed after the first successful fetch. `FederatedJwtAuthProvider::new`, and so `MqttBroker::with_config` and `mqttv5 broker --jwt-config-file`, now return `MqttError::Configuration` for such values, and `JwksCache::add_endpoint` now returns `Result<()>` and refuses them too. Cached keys are checked for expiry by their age instead of a precomputed expiry instant, so no cache TTL can overflow. `mqttv5 broker --jwt-jwks-refresh` still caches keys for 24 times the refresh interval, now capped at one year. When the broker uses federated JWT authentication, `BrokerConfig::validate`, and so a reload of the configuration file, refuses such values for every enabled issuer too, so a reload with them is rejected and the running configuration is kept. Disabled issuers, and the federated settings of a broker that uses another authentication method, are not checked, as the provider does not use them. `JwtKeySource::validate` and `FederatedJwtConfig::validate` are new, and the limits are `MIN_JWKS_INTERVAL_SECS` and `MAX_JWKS_INTERVAL_SECS` in `mqtt5::broker::config`, which the provider and the CLI use as well.
- **The broker refuses client publishes and wills on `$SYS` topics unless `allow_client_sys_publish` is set** (#246). By default a PUBLISH from a client whose topic is `$SYS` or starts with `$SYS/` is refused as if the auth provider had denied it: on MQTT 5 with Not authorized in the PUBACK or PUBREC at QoS 1 and 2 and dropped at QoS 0, and on MQTT 3.1.1 by closing the connection at QoS 1 and 2 and dropped at QoS 0. A will on such a topic, delayed or not, is dropped when it would be published, so it is neither delivered nor retained. This holds whatever the auth provider or ACL allows, on the native and the wasm broker. MQTT 5 §4.7.2 says a server SHOULD prevent clients from using `$` topics to exchange messages; before, a client could publish next to the broker's own `$SYS` statistics and other clients subscribed to that topic received it. The new `BrokerConfig::allow_client_sys_publish` (config file key `allow_client_sys_publish`, default `false`; `allowClientSysPublish` on the wasm `BrokerConfig`) restores the earlier behaviour, where the auth provider and ACL decide, for embedders that take client requests on `$SYS` topics. A configuration reload that changes it applies to connections the native broker accepts after the reload, and a delayed will there follows the setting of the connection that set it. The wasm broker applies a change at once to open connections, and a delayed will follows the setting in force when it is scheduled. Adding the field breaks code that builds `BrokerConfig` with an exhaustive struct literal. The broker's own `$SYS` messages and other `$` topics such as `$x/chat` are unchanged.
- **`ClientPublishEvent` has a new public field, `roles: Arc<[String]>`** (#479). `ClientPublishEvent` is not `#[non_exhaustive]`, so code that builds it with an exhaustive struct literal, or destructures it with a pattern that names every field and no `..`, no longer compiles. Handlers that read its fields are unaffected.

### Added

- **`MessageRouter::route_message_local_only_with_share_subscriptions` selects shared subscriptions by group and topic filter, and `MessageRouter::shared_subscriptions_for` lists the shared subscriptions a router would serve for a topic** (#283). MQTT identifies a shared subscription by its share name and topic filter, so `$share/g/sh/+` and `$share/g/sh/x` are two subscriptions, but `route_message_local_only_with_share_groups` selects by share name only and serves every matching filter of a listed group. A cluster node that was assigned `(g, sh/x)` while another node served `(g, sh/+)` therefore also served its own `(g, sh/+)` members for a publish on `sh/x`, a duplicate delivery to `(g, sh/+)`. The new method takes `(group, topic_filter)` pairs, with the filter written without the `$share/{group}/` prefix, and serves only the listed subscriptions, while the name-only method is unchanged. `shared_subscriptions_for(topic)` returns a `SharedSubscriptionServed { group, filter, has_online_member }` for each matching shared subscription with a connected member, or whose members are all offline and would be queued a message. Queuing needs storage on the router and a delivery QoS above 0, and the delivery QoS is the lower of the publish QoS and the QoS of the first member that subscribed, which is the one queued, so a subscription whose first member subscribed at QoS 0 is not listed while its members are offline. It uses the same matching and member selection as routing, so an embedder no longer has to rebuild this from subscribe, connect and session events. `SharedSubscriptionServed` is `#[non_exhaustive]` and the list is sorted by group, then filter.
- **5 more client conformance tests, from `crates/mqtt5/tests/conf_client_offline_queue.rs`** (#166). They check that a client does not send a message queued while offline that exceeds the Maximum Packet Size of the connection it is flushed on, does not resend an unacknowledged PUBLISH on a resumed session whose CONNACK lowered Maximum QoS, Retain Available or Maximum Packet Size below it, and does not resend an unacknowledged PUBLISH after reconnecting with Clean Start 1. Each also requires a conforming marker PUBLISH on the wire, so a client that sends nothing does not pass. MQTT-3.1.2-4 binds the Client as well as the Server by its text, so the manifest now applies it to both and it is Tested, which makes 206 of 251. All 18 tests stay in that file, because each also checks an mqtt5 API outcome the suite cannot observe. Each cited rule was checked by breaking it in the mqtt5 client: 4 mutations, and every target test failed on the assertion for that rule.
- **`BrokerEventHandler::on_publish_refused` and `ClientPublishRefusedEvent`** (#451). An application that embeds the broker had no way to see a publish its auth provider refused, so it could not answer a refused request, and the requester only saw a timeout, or nothing at QoS 0. The new hook fires for every publish the broker refuses by authorization, including the `$SYS` topics it refuses by default: a client PUBLISH at QoS 0, 1 or 2 on MQTT 5 and 3.1.1, and a will, delayed or not. For a client PUBLISH it fires before the broker sends the Not authorized PUBACK or PUBREC, or closes an MQTT 3.1.1 connection. The event carries the client id, user id, the connection's roles and `identity()` as on `ClientPublishEvent`, the topic, payload, QoS, the reason code (`NotAuthorized`), the response topic, correlation data and user properties, and `is_will`. The user properties hold the `x-mqtt-sender` and `x-mqtt-client-id` values the broker injects, never values the client sent under those keys. The broker sends nothing more itself: an application that wants to answer a refused request publishes the reply on the response topic. The hook is awaited where it fires, as `on_client_publish` is: in the connection's task for a client PUBLISH and an immediate will, so a slow handler holds up that connection as it does for `on_client_publish`, and in the delayed will's own task for a delayed will. A slow handler for a refused will that is not delayed also holds up that connection's teardown and its `on_client_disconnect`, and one for a refused delayed will published during broker shutdown holds up shutdown's wait for pending wills, which gives up after 5 seconds. It has a default body that does nothing, so existing handlers compile unchanged. The wasm broker has the same event as `onPublishRefused`, fired asynchronously like its other callbacks, with `clientId`, `userId`, `roles`, `topic`, `qos`, `reasonCode` (135), `payload`, `responseTopic`, `correlationData`, `userProperties` and `isWill`.
- **22 more client conformance tests, from `crates/mqtt5/tests/conf_client_d.rs`** (#166). They cover the Topic Names, Topic Filters and Shared Subscription filters a client must not send, the initial send quota and the packets a client still handles at a send quota of zero, the AUTH Reason Codes and Authentication Method of a connect and a re-authentication, no AUTH from a client without an Authentication Method, and closing the connection after a failed re-authentication, a refusing CONNACK or a server DISCONNECT. They cite 17 statements, and MQTT-4.9.0-2 is now also cited by the existing offline queue flush test; 4 statements that had no test are now Tested, so 205 of 251 are. Each topic test also requires a valid control topic or filter on the wire, so a client that refuses everything does not pass. The client adapter can give a client a challenge handler without an Authentication Method in its CONNECT. Some citations were corrected while porting: the close after a CONNACK 0x8C or 0x87 during authentication cited MQTT-4.12.0-1 and MQTT-4.12.0-4, which bind the Server, and now cites MQTT-4.13.2-1; the initial send quota test asserted exactly Receive Maximum, where MQTT-4.9.0-1 asks for a non-zero quota not above it. Eleven tests stay in that file: the eight WebSocket tests, which need a WebSocket transport in the scripted broker, and three that check behaviour without a client statement. Four duplicates of tests already in the suite are removed. Each cited rule was checked by breaking it in the mqtt5 client: 20 mutations, and every target test failed on the assertion for that rule.
- **`ClientPublishEvent::roles` and `ClientPublishEvent::identity`** (#479). Since 0.50 the roles a connection's credentials give it (for example the roles of a federated JWT in `TrustedRoles` mode) were kept only on the connection, so an embedder that called `authorize_publish` with `Identity::new(client_id, user_id)` from an `on_client_publish` handler, for example to check a request's response topic, could get a different answer than the broker did for the same publish. The event now carries the roles of the connection that sent the publish, taken when the publish arrives, so they follow a re-authentication on that connection and are never another connection's roles, even one of the same user or one that later takes over the session. `identity()` returns the `Identity` the broker authorized the publish with, so `MqttBroker::auth_provider().authorize_publish(event.identity(), topic)` gives the broker's answer. Without a provider installed with `with_auth_provider`, a configuration reload is the exception: each connection authorizes with the provider that was current when it was accepted, so connections accepted after a reload use one built from the new configuration, while `auth_provider()` still returns the one built at startup (#529). An installed provider is kept across reloads and is what `auth_provider()` returns. The connection keeps its roles as an `Arc<[String]>`, so filling the field adds no allocation per publish.

### Changed

- **The broker writes the PUBLISH packets of one delivery batch to the client in a single write** (#230). Each delivered PUBLISH was its own write and flush, so a backlog cost one `sendto` and one TCP segment per message. When a connection's writer wakes it now encodes the messages it drains in that batch (at most `drain_batch` messages and at most 64 KiB, while a larger packet is written on its own) into one buffer and writes and flushes it once. It never waits for more messages, so a lone message is written at once as before, and every message keeps its packet identifier, inflight record, Receive Maximum and Maximum Packet Size checks, and publish statistics. Over WebSocket a batch is one binary frame holding several MQTT packets, which MQTT 5 allows. QUIC connections keep one write per message, because their delivery strategy can choose a different stream for each message and quinn already packs stream writes into packets. The write timeout (about 1.25 times the keep alive, or 300 seconds without one) now measures how long the transport goes without accepting bytes instead of how long one write takes, for every packet the broker sends. A slow consumer that keeps reading is therefore never cut off because a batch takes longer than the timeout to drain, and a consumer that stops reading is still disconnected once the timeout passes, or within about twice the timeout when it sends data while the write is stalled, since that wakes the write once. A session takeover that arrives while such a write is still in progress ends the write at once instead of waiting for it to finish: the old connection is closed without the Session taken over DISCONNECT, since part of a packet may already be on the wire, and its unacknowledged QoS 1 and 2 messages go back to the session for the new connection as in any takeover.
- **The workspace release profile optimizes for speed (`opt-level = 3`) instead of size (`"z"`)** (#233), so the `mqttv5` release binaries and the Docker image are built for speed. In the measurements in #233 this lowered broker CPU by 10 to 20% at the same load and raised the fan-out ceiling from 258K to 296K deliveries/s; the stripped Linux binary grows from 8.5 MB to 13.4 MB. The wasm builds in `release.yml`, `cargo make wasm-build`, `examples/build.sh` and the `wasm-pack build` commands in `WASM_USAGE.md` and the codec-compression and google-jwt-auth examples set `CARGO_PROFILE_RELEASE_OPT_LEVEL=z`, so the npm package stays size-optimized; a wasm build with plain `--release` grows from 1.64 MB to 1.88 MB.
- **`mqttv5 broker --help` writes identifiers in five option descriptions in backticks** (#514). The `--scram-file` format, the `--jwt-role-map` format and the `--jwt-role-claim` and `--jwt-trusted-role-claim` examples are shown in backticks instead of plain text or double quotes, and `--jwt-auth-mode` says "external identity provider" instead of "external IdP". With the `opentelemetry` feature the `--otel-endpoint` example is shown as `<http://localhost:4317>`. The `bench` and `broker` commands no longer unwrap locks, options or conversions: a poisoned lock in `mqttv5 bench` keeps the samples recorded so far instead of panicking, and with a system clock set before 1970 `mqttv5 bench` stamps messages with 0, which the receiver already treats as unstamped, instead of panicking. `mqttv5 bench --duration` and `--warmup` reject values above one year (31536000 seconds) with an argument error, where a huge value panicked when the end time or the HOL stats buffer was computed. `mqttv5 broker --jwt-jwks-refresh` accepts 1 second to one year: 0 made the JWKS refresh task panic so keys were never refreshed, and a huge value crashed the broker at startup when the cache expiry was computed. With 65536 or more HOL topics, spike detection no longer wraps its topic count to 0; trace records still store topic indices up to 65535. `mqttv5 bench --help`, the broker's error messages and its log output are otherwise unchanged.
- **The broker no longer copies a PUBLISH's properties for every subscriber, and encoding a string no longer allocates** (#231). `Properties` now shares its property map between clones and copies it only when a clone is changed, so the copy routed to each subscriber shares the publisher's properties (including the injected `x-mqtt-client-id` and `x-mqtt-sender` user properties) unless that subscriber needs a Subscription Identifier added. `encode_string` writes the length and the bytes straight into the buffer instead of building an `MqttString` and a temporary vector, which every packet encode with a topic or string property did once or more. The subscriber connection also stops copying the topic name of every PUBLISH it sends unless the connection is QUIC. With 32 subscribers and a PUBLISH carrying a content type and three user properties, routing and encoding one delivery went from about 52 allocations to about 2. The bytes each subscriber receives are unchanged, property order included. Decoding or building a `Properties` that holds at least one property makes one more allocation than before, for the shared map; on the broker that is one per inbound PUBLISH, since the injected `x-mqtt-client-id` is always added.

### Fixed

- **A retained file from 0.22.1 or earlier whose old name is also a valid version 3 name is served under the topic it holds** (#523). Releases up to 0.22.1 named `room/a` as `room_slash_a.json`, which is also the version 3 name of the topic `room_slash_a`. When such a file kept its old name because staging failed, or because it could not be read at start, the backend served it as `room_slash_a`, a topic that was never published, and never as `room/a`. While a migration is incomplete, a root file whose name contains `_slash_`, `_plus_`, `_hash_` or `_dollar_` in any ASCII case is now treated as a possible waiting copy and judged by the topic it holds, as other waiting copies are, so `room_slash_a.json` holding `room/a` is served as `room/a`, and one holding `room_slash_a` is still served, stored and removed as `room_slash_a`. A file of that kind that cannot be read at start now leaves the migration incomplete, so a later start migrates it once it is readable, and until then it is tied to its topics by its name: the reads do not serve them from other copies, and a store or remove of them returns the error instead of letting the old message come back.
- **A start during an incomplete retained migration keeps a hashed retained file it cannot read, and never serves an older copy in its place** (#522). When `retained/.migrating` existed, a start staged every retained file whose name was not the version 3 name of the topic it holds. A hashed file (`~` and the SHA-256 of a long topic) that could not be read at that moment failed the check, so it was staged and renamed to `%7E<hash>.json`, under the topic `~<hash>`, and an older waiting copy of the same topic then took its name. The older message was served from then on, and the newer one under the bogus topic. In a version 3 directory, a hashed file that cannot be read now keeps its name, and a waiting copy is never renamed over a current file that cannot be read: it stays in `retained/.migrating` and the migration stays incomplete, so the reads keep refusing to serve the topic from its older copies, as described for #508, and a later start finishes the migration once the file is readable. A hashed file that can be read but does not hold the topic its name hashes is still migrated as before. In a directory from before version 3, a file with a name of this shape is migrated like any other file: by the topic it holds when it can be read, and by its name, as the literal name of its topic, when it cannot.
- **Retained files from 0.22.1 and earlier whose topic holds a `%` are migrated and served** (#521). Releases up to 0.22.1 named retained files with `_slash_`, `_plus_`, `_hash_` and `_dollar_` and kept `%` as it was, so a topic such as `sale/50%off`, `rate/100%` or `x%2/y` was stored as `sale_slash_50%off.json`. The version 3 migration required every file name to percent decode to a valid topic before it read the topic from the file, so such a file was skipped with a warning, kept its old name, and its retained message was never served. The migration and the reads of files waiting for migration now also accept a file whose name does not decode when the name is the 0.22.1 name of the valid topic stored in it, ignoring ASCII letter case (a case-insensitive file system may keep the name another topic of that file was first stored under), and use that topic. A directory that 0.56.0 already opened, which kept such files under their old names, has them renamed on the next start: when the version is 3, each start renames the files whose names do not decode and are the 0.22.1 name of the topic they hold, and leaves every other file as it is. Every other file whose name does not decode to a valid topic is still skipped with a warning, so a name that no release could have written for the topic it holds, such as `bad%zz.json` holding `bad/zz`, is not served, and the expiry sweep leaves it alone once the migration is complete. A 0.22.1 file of this kind that cannot be renamed waits as other files do: it is served under the topic it holds, storing or removing a message under that topic deletes it, and while it cannot be read it is tied to its topic by its 0.22.1 name, so the topic is not served from its other copies and a store or remove of the topic returns the error, as described for #508 and #507.
- **A JWKS RSA key with an empty modulus or exponent is skipped instead of panicking** (#519). Converting such a key to DER indexed the first byte of an empty integer, which panicked the broker at startup when the first fetch returned it, or ended the refresh task later. It is now a parse error for that key only, and the other keys in the set are kept.
- **The federated JWT provider error no longer repeats "Configuration error"** (#519). A missing static key file was reported as "Configuration error: Failed to create federated JWT provider: Configuration error: Failed to read key file". The inner prefix is now gone.
- **`FileBackend` serves one retained message per topic while an incomplete storage migration leaves old copies waiting, and an older copy never comes back** (#508). After an incomplete migration from version 2, a file that could not be renamed waits under `retained/.migrating` (or keeps its old name). `get_retained_message` ignored these waiting copies, so it returned `None` for a topic that `get_retained_messages` served, and the reads served the newest copy that had not expired, so an older message came back once a newer one expired. Every read now follows the MQTT replacement rule: the topic's retained message is its newest copy by store time among the current file and the waiting copies (the current file wins a tie, then the first listed waiting copy), and when that copy has expired the topic has no retained message. `get_retained_message` also serves a waiting copy when the version 3 path is a directory (the usual reason a rename fails), and a failed delete of an expired file is logged instead of failing the lookup. When a copy of a topic exists but cannot be read, the topic is not served from its other copies: `get_retained_message` returns the error, the filter reads serve nothing for the topic, and nothing of the topic is expired, so an unreadable newer copy is never replaced by an older one or deleted. An unreadable current file is tied to its topic by its version 3 file name, hashed or not. An unreadable waiting copy can only be tied to a topic by its old file name, which a file system that folds case or Unicode normalization may have stored in another form. The name is percent decoded as later releases write it, and that result is also read with the `_slash_`, `_plus_`, `_hash_` and `_dollar_` names of releases up to 0.22.1 replaced by `/`, `+`, `#` and `$`. The copy counts for a topic when either reading has the same number of levels as the topic and each pair of levels is equal ignoring ASCII case, or either level of the pair contains a non-ASCII character. For example `Ärger.json` counts for `ärger`, `Room_slash_a.json` for `Room/a`, and `Bäume%2Fa.json` for any two-level topic whose second level is `a` or `A`. While such a copy stays unreadable, those topics return the error or are left out of filter reads. A copy also counts for a topic when its name matches the name releases up to 0.22.1 gave that topic, with the name split at `_slash_`, `_plus_`, `_hash_` and `_dollar_`, the same token at each position, and each pair of parts compared by the same rule as levels, so 0.22.1 names that read back as another topic are tied to their own, in any ASCII case or Unicode normalization form (#524): `Room_slash_a_plus_b.json` counts for `Room/a_plus_b`, `Room_slash_a_slash_b.json` for `Room/a_slash_b`, `back_slash_slash_x.json` for `back_slash/x` and `Room_slash_a%41.json` for `Room/a%41`. A hashed staged name is not tied to its topic. When the newest copy has expired, the lookup and the expiry sweep delete the topic's older copies first and the expired copy last, so a delete that fails never lets an older copy be served. The expiry sweep also visits the waiting copies, judging each by the topic it holds, and judges each version 3 file under the topic its name encodes, as the reads do, so an expired file whose content names another topic is still removed. While a migration is incomplete, lookups wait for a store, remove or expiry of retained messages in progress, so a lookup never returns a copy that a concurrent remove or store already replaced; stores and removes are serialized with each other only in that state. On start, the migration keeps a newer current file over an older waiting copy whether or not it has expired. While a migration is incomplete, the backend stops looking for waiting copies once a complete scan finds none, so lookups no longer list the whole retained directory on every call until the next restart; a scan that could not read every entry does not count.
- **Removing or storing a retained topic whose pre-migration copy cannot be deleted no longer brings that copy back** (#507). `remove_retained_message` deleted the current file before the waiting copy, so when the waiting copy could not be deleted the call failed and the older pre-migration message was served for the topic from then on, also after a restart. It now deletes the copies of the topic in the order they would be served, the served one last (ties follow the listing order), so a failed remove leaves the topic serving the message it had before the call. When a waiting copy that could belong to the topic cannot be read (an I/O error, not damaged content, which is quarantined as before; the copies that count are those described for #508), `remove_retained_message` and `store_retained_message` return the error and change nothing, so that copy cannot come back once it is readable again. A remove of a topic whose version 3 path is a directory and that has no waiting copy succeeds without deleting anything, as the reads already treat that directory as no message; it failed with an I/O error before. `store_retained_message` returned an error when it could not delete a waiting copy although the new message was stored and served; it now keeps a waiting copy that is not newer than the stored message, logs a warning and succeeds, since the stored message replaces it even after it expires, and returns the error only when the waiting copy is newer and is therefore still served.
- **The build commands in the mqtt5-wasm websocket, acl-permissions and change-only-delivery example READMEs work as written** (#511). The websocket README ran `wasm-pack build` at the workspace root with a `wasm-client` feature that does not exist, and the other two ran `wasm-bindgen` on a `../target` path that does not exist without saying how to build the wasm file. Each now runs `CARGO_PROFILE_RELEASE_OPT_LEVEL=z wasm-pack build --target web --out-dir examples/<example>/pkg` from `crates/mqtt5-wasm`, with `--features client` for websocket and `--features broker` for the two in-tab broker examples. The websocket README also names its real default broker, `ws://broker.hivemq.com:8000/mqtt`, links the client source at its current path and declares `encoder` in its connection snippet. `examples/build.sh` no longer copies the package into an `examples/qos2` directory that does not exist, reads the wasm file from `CARGO_TARGET_DIR` when it is set, and writes the package to the ignored `examples/pkg` instead of an untracked `crates/mqtt5-wasm/pkg`. The examples README no longer lists the `qos2` example, and it now says the script builds with `cargo build` and `wasm-bindgen`.
- **A `Storage::store_retained` or `Storage::remove_retained` call dropped before it returns leaves the retained cache in agreement with the backend** (#489). Both changed the cache before awaiting the backend, so a dropped `store_retained` left the cache serving a message the backend never stored, and a dropped `remove_retained` left it without a message the backend still held. Each call now first takes a retained write lock and then runs in a spawned tokio task that holds the lock, calls the backend, and changes the cache only when the backend call succeeds. Once a call has the lock it runs to completion even if the caller is dropped; a call dropped while still waiting for the lock is not applied. Reads of cached topics no longer wait for a `store_retained` or `remove_retained` backend call in progress, and a failed backend call leaves the cache as it was instead of putting the previous entry back. Both methods now need a tokio runtime, and a backend call that panics is returned as an `Io` error with the cache unchanged. `RetainedMessages` forwards to these methods. The broker's own retained store was not affected.
- **`BridgeStats::last_error` keeps a fallback protocol's configuration error across connection rounds** (#488). When the primary protocol failed with a network error and a fallback (such as QUIC or TLS with a `ca_file` that does not load) failed with a configuration error, each new round's first primary error replaced the configuration error, so `last_error` showed the primary's connection error through the primary retries and their `first_retry_delay` waits. The configuration error now stays until the bridge connects, or until the protocol that produced it fails in a later round with another error, which is then shown at once (so a fixed `ca_file`, on the primary or a fallback, stops being reported on that protocol's first attempt in a later round), or a round ends without a configuration error. The first configuration error in a round is still kept over later ones in that round.

## [mqtt5 0.56.0] - 2026-12-14

### Breaking

- **A bridge that sets only one of `client_cert_file` and `client_key_file` is refused** (#425). `BridgeConfig::validate()` refuses it for every protocol, so such a bridge fails at broker startup and in `add_bridge` and `reload_bridge` with a configuration error. Before, a TLS bridge with only one of the two connected without a client certificate, and a QUIC bridge was refused only when it connected.
- **A bridge whose encrypted connection would fall back to plain TCP is refused when it has a password** (#289). With `protocol` set to `tls`, `quic` or `quicsecure`, a plain TCP fallback (`fallback_tcp`, or `tcp` in `fallback_protocols`), a `password`, and `use_tls` off, the fallback would send the password unencrypted. `BridgeConfig::validate()` now refuses such a bridge at startup and in `add_bridge` and `reload_bridge` unless the new `allow_fallback_credentials_without_tls` is set to `true`. Configuration files without the field still parse (it defaults to `false`).
- **`BridgeConfig` has a new public field, `allow_fallback_credentials_without_tls`** (#289). `BridgeConfig` is not `#[non_exhaustive]`, so code that builds it with an exhaustive struct literal no longer compiles. Code that uses `BridgeConfig::new` is unaffected.

### Added

- **`StorageBackend::remove_expired_retained_message`** (#452) removes a retained topic only if the message stored there has expired. Its default reads the topic through the backend's own `get_retained_message` and removes nothing itself; `MemoryBackend` checks and removes under one lock.
- **`StorageBackend::get_all_retained_messages`** (#403) loads every stored retained message with no topic filter, `$` topics included. Its default calls `get_retained_messages("#")`, so other backends behave as before.
- **`MessageRouter::settle_retained_removals`** (#404) waits for the background writes that remove expired retained messages from storage. Code that drives a `MessageRouter` with file storage without `MqttBroker::run` must call it before dropping the storage and reopening its directory. `MqttBroker::run` calls it on shutdown.
- **`MessageRouter::publish_pending_wills_now` and `MessageRouter::will_settle_signal`** (#438). `publish_pending_wills_now` asks every connection with a pending delayed will to publish it now and waits until they have; `MqttBroker::run` calls it on shutdown, before the storage flush. Code that drives a `MessageRouter` without `MqttBroker::run` calls it to get the same behaviour.
- **`BridgeConfig::allow_fallback_credentials_without_tls`** (#289). See Breaking.
- **`BridgeManager::with_state_dir` and `BridgeConnection::with_state_dir`** (#480) give bridges a directory for the filters they subscribed on each remote broker. See Fixed.

### Changed

- **A delayed will pending at shutdown is published when the broker shuts down**, not after its Will Delay Interval (#438). The broker does not re-arm stored wills at restart, so such a will was lost before.
- **The shutdown storage flush is bounded by the size of the buffered batch, not by a timer** (#438), so a large backlog lengthens shutdown instead of being partly lost.
- **A `FileBackend` dropped without `shutdown()` keeps its directory locked until its writer has written what was queued** (#438). Writes issued after `shutdown()` are not persisted; the backend logs them with their counts when it drops. Code that drops a backend and reopens its directory right away should call `shutdown()` first.

### Fixed

- **A subscriber on QUIC `PerTopic` delivery keeps receiving past 100 topics.** The broker closed one server stream and then waited to open another, which a subscriber that had granted 100 streams did not allow, so the connection stalled and was dropped. The first 100 topics now each keep a stream for the life of the connection, later topics share those streams by topic hash, and a topic or flow whose stream the subscriber does not allow is sent on the control stream. The broker no longer closes a topic stream after 300 seconds idle or to make room for another topic.
- **The `mqtt5-wasm` broker refuses a client beyond `maxClients`** (#393). The setting was copied into the resource limits, but no client port was checked against them, so every client was accepted. A new client port is now checked before its CONNECT is read, and when `maxClients` clients are connected the broker closes it without a CONNACK, as the native broker closes a connection it refuses. A client that disconnects frees its place. Every wasm client counts as the same address, so the per-address limit is set to `maxClients` instead of the `ResourceLimits` default of 100, and the connection rate limit is 10000 per second, as on the native broker.
- **A SUBSCRIBE refused in its SUBACK leaves the filter's earlier QUIC flow record in place even when the `subscribe` future was dropped before the SUBACK** (#498). In a session where the client records the QUIC flow of each SUBSCRIBE (flow headers on), the earlier record of a refused filter was put back only inside the `subscribe` future, so a future dropped before its SUBACK kept the refused SUBSCRIBE's record, on any transport, and a later UNSUBSCRIBE of that filter after a QUIC resume went to the wrong flow, was answered No Subscription Existed, and left the subscription in place. The client now applies the SUBACK's reason codes to the flow records when the SUBACK arrives, whether or not the future is still waiting for it. A filter repeated in one SUBSCRIBE keeps the new record when any of its entries was granted, since a refused entry does not remove the subscription an earlier entry made (MQTT 5 3.8.4).
- **A bridge dropped without being stopped closes its remote connection** (#493). Dropping a `BridgeManager` without calling `stop_all` aborted the bridge tasks but left each bridge's client connected to the remote broker, sending keepalives with nothing left to use it. A bridge dropped before it was stopped, including one whose `remove_bridge`, `reload_bridge` or `stop_all` was cancelled before the bridge's `stop()` returned, is now stopped in a task spawned on the runtime the bridge ran on, which disconnects its client.
- **A QUIC client that resumes its session over flow headers keeps its flow-bound subscriptions on their flows** (#481). The client numbered its data flows from 1 again on every connection, while the broker keeps a resumed session's subscriptions bound to the flow they were made on. After a reconnect with `clean_start = false` and a topic stream strategy, the flow id that carried a subscription went to another topic, so an UNSUBSCRIBE for it was answered No Subscription Existed and the subscription stayed, a second SUBSCRIBE to the same filter made a second subscription and every message arrived twice, and when the client did not reopen that flow id within the flow expire interval the broker expired the flow and the subscription with it. Flow ids now stay unique across the connections of a session (MQoQ §9.4). The client records the flow each SUBSCRIBE went on, and when it resumes its own session over QUIC with flow headers on, it reopens each such flow with its flow id and `clean` unset (MQoQ §9.15), with any stream strategy, and sends a SUBSCRIBE or UNSUBSCRIBE for that filter on it; a SUBSCRIBE or UNSUBSCRIBE for a filter subscribed on the control stream, or without flow headers, stays there, and a SUBSCRIBE refused in its SUBACK leaves the filter's earlier flow in place. The other topic flows keep their flow ids and are reopened when their topic is next sent on. When a connection does not resume the client's session (a clean start, a session the broker no longer has, or another client id), on any transport, the recorded flows are forgotten and new flows get new ids.
- **With file storage, retained messages of topics that differ only in letter case or Unicode normalization keep their own files on case-insensitive file systems** (#472). The file name kept the topic's letters as they were, so on the default macOS volume (and likely NTFS) `Room/a` and `room/a` shared one file: one retained message was lost, and after a restart the other was served under the wrong topic. Retained file names now percent-encode every byte except `a-z`, `0-9`, `-`, `_` and `.`, and a name that would be longer than 200 bytes is `~` followed by the SHA-256 of the topic in hex, with the topic read from the file. Topics too long for a file name, which could not be retained in file storage before, are now stored. This is storage format version 3: a version 1 or 2 directory, or one that has a `retained` or `sessions` directory but no version file (migrated as version 2 when it has a session log, otherwise as version 1, so its per-session files are imported), has its retained files renamed on open, each to the name of the topic stored in it (or decoded from its name when its content does not parse), so a file that two topics shared is served under the topic of the message it kept, and earlier brokers refuse a version 3 directory, so back up the storage directory before upgrading. If a file already has the new name of a renamed file's topic, the copy with the older message is dropped. The files to rename are first moved to `retained/.migrating`, and the version file is set to 3 before the first rename, after per-session files are imported, so the import runs once and an earlier broker refuses a partly renamed directory (#496). If `retained/.migrating` cannot be created, version 3 is not written (a directory whose session files were imported is set to version 2) and the next start renames the retained files again. A file that cannot be renamed stays in `retained/.migrating` and is served under the topic it holds, where no write to another topic can replace it; storing or removing a message under its topic deletes it, and every start retries the rename until it succeeds, so while the failure persists (a directory or an unwritable entry in the way, say) the file keeps that place. A retained file whose name does not decode to a valid topic name, or whose hashed name is not the hash of a valid topic it holds, is skipped with a warning.
- **A filter removed from a bridge's incoming mappings is unsubscribed on the remote after a broker restart** (#480). The bridge unsubscribed only filters it had subscribed in the same process, so a remote that kept the bridge's session went on delivering a removed filter's messages: with a shared filter, the remote kept giving the bridge its share of the group, and the bridge dropped them. With file storage (`StorageConfig` `backend` `File` and `enable_persistence`), each bridge now keeps the filters it subscribed on each remote in `<base_dir>/bridges/<bridge name>.json` (every byte except `a-z`, `0-9`, `-` and `_` percent-encoded, so names that differ only in case get separate files; a name longer than 200 bytes once encoded becomes `~` followed by the SHA-256 of the bridge name in hex), and after a restart that finds its session on the remote it unsubscribes the ones no longer mapped. When the remote reports no session, nothing is unsubscribed. A missing file is ignored, an empty or unreadable one is ignored with a warning, and the bridge keeps the earlier behaviour for that restart. Bridges without file storage, and the first restart after upgrading from a version without this file, keep the earlier behaviour: a removed filter stays subscribed until the remote session ends.
- **A bridge added while another of the same name is being removed keeps running** (#457). `BridgeManager::remove_bridge` freed the name before it stopped the old bridge and only then took the task stored under that name, so an `add_bridge` that landed in between returned `Ok` and stayed listed while its task was aborted, and the old task was left detached. The bridge and its task now leave the manager together before the stop, and `remove_bridge` and `reload_bridge` wait for the task they abort, as `stop_all` did. `stop_all` takes the bridges out one at a time as it stops them, so a bridge added while it runs under a name it did not find at its start stays listed instead of being cleared from the manager while it keeps running, and a cancelled `stop_all` leaves the bridges it had not reached listed and running. A `reload_bridge` overtaken this way by an `add_bridge` of the same name keeps the added bridge and returns an "already exists" error instead of replacing it.
- **A shutdown requested through `BrokerShutdownHandle::shutdown()` or `MqttBroker::shutdown()` before `MqttBroker::run()` starts listening for it stops the broker** (#466). The request was a broadcast that reached only listeners present at that moment, so spawning `run()` and calling `shutdown()` before the spawned task first ran, or during its startup, left the broker running. The request is now latched and `run()` shuts down as soon as its startup completes.
- **A publish rewritten by `BrokerEventHandler::on_client_publish` with `PublishAction::Transform` is acknowledged by the packet the client sent** (#477). The acknowledgement followed the transformed packet. One built with `PublishPacket::new` has no packet identifier, so the connection task panicked whenever the transformed packet had QoS 1 or 2: after routing for QoS 1, before routing for QoS 2. A transformed packet with QoS 0 was routed and the client got no acknowledgement for its QoS 1 or 2 publish. The broker now acknowledges with the client's QoS and packet identifier and routes the transformed packet. The broker publish handler no longer calls `unwrap()`.
- **A bridge routes a message its remote queued to the mapping it was queued for, after a restart that reorders the incoming mappings** (#341). Each remote filter's Subscription Identifier was its position among the distinct remote filters of the incoming mappings, and a remote that keeps the bridge's session queues a message with the identifier it had when the message arrived, so after a restart with the mappings in another order the message took the mapping now at that position: with `a/#` (local prefix `fromA/`) and `b/#` swapped, `a/x` reached the local broker as `fromB/a/x`. The identifier is now a hash of the remote filter, from 65536 to 268435455, and does not depend on the order of the mappings. An identifier selects a mapping only when the message's topic matches that mapping's filter; when two filters' hashes collide and a filter is added, an identifier can name a filter that does not match, and such a message is routed by its topic, while a message queued under a colliding filter's probed identifier before the filter it collided with was removed is dropped. A message whose identifiers select no current filter is routed by its topic when they are all below 65536, as a message queued by an earlier version carries, or name a current filter, and dropped otherwise: its filter was removed from the configuration while the remote session kept the subscription, and routing it by topic would deliver it to the mappings that remain, a second time when one of their filters also matches it. A positional identifier is not resolved by position, since the upgrade may have reordered or inserted filters; so when the earlier version subscribed several filters that match one topic, the remote queued a copy of the message per filter, and each copy reaches every mapping whose filter matches. The positional fallback also applies to live messages: a filter removed while upgrading from a positional version stays subscribed in the remote session under its old identifier, and its messages that also match a remaining filter arrive twice until that remote session is cleared (#480).
- **The `mqtt5-wasm` broker applies `maxMessageRatePerClient` and `maxBandwidthPerClient`** (#371). It never registered its connections with the resource monitor, so neither limit had any effect. A `QoS` 1 or `QoS` 2 PUBLISH over a limit set above 0 is now refused with Quota exceeded, a `QoS` 0 one is dropped, and an MQTT 3.1.1 connection, which has no way to refuse a `QoS` 1 or `QoS` 2 PUBLISH, is closed. Both settings default to 0, which means no limit.
- **Retained messages are written to storage in the order they were applied in memory** (#431). Before, two concurrent retained publishes to one topic could leave the older value in storage, and a restart then served it. Concurrent retained publishes to one topic on file storage now share one storage write.
- **When `run()` returns, every acknowledged QoS 1 and 2 message still undelivered to a stalled subscriber is in storage, and the storage directory stays locked until that last write lands** (#438). Before, part of the backlog could still be in the write-behind buffer when `run()` returned, and a broker started on the same directory could read it before those writes landed.
- **An expired retained message no longer holds a `max_retained_messages` slot or counts in `$SYS/broker/retained/count`** (#404). When a retained publish would be refused by the limit, the broker first removes expired retained messages and writes the removals to storage.
- **With file storage, a retained message keeps its Message Expiry Interval across a broker restart** (#445). Before, it never expired after a restart and was delivered without the interval. An unreadable retained file is now skipped with a warning at startup instead of stopping the broker from starting. Expired-message cleanup also continues past an unreadable file instead of stopping.
- **With file storage, an unreadable inflight file or per-client inflight directory no longer stops the broker from starting** (#458). Before, `run()` returned the read error from the startup expiry cleanup, and loading a session's inflight messages failed so none of them were restored. An unreadable file is now skipped with a warning and the client's other inflight messages are restored; an unreadable per-client directory is skipped with a warning and that client's session loads with no inflight messages. The skip itself changes nothing on disk, and a skipped message is not restored.
- **Retained messages on `$` topics survive a broker restart with file storage** (#403). Stored `$SYS/` values from an earlier run are not served; the broker publishes its own `$SYS` topics again. `$` retained messages loaded at startup count toward `max_retained_messages`, as they did before the restart.
- **Reading an expired retained message through `MemoryBackend::get_retained_message` or `Storage::get_retained` no longer deletes a newer message stored for the same topic** (#452). The broker's own retained store was not affected.
- **`Storage` keeps its retained cache and its backend in agreement under concurrent calls** (#460). A `get_retained` that missed the cache could put back a message a concurrent `remove_retained` had just removed, and two concurrent `store_retained` calls could leave the cache and the backend holding different messages. `store_retained`, `remove_retained`, `initialize` and the cache-miss path of `get_retained` now hold the cache lock across the backend call, so `initialize` can no longer put back a message removed while it was loading, and `store_retained` and `remove_retained` put the previous cache entry back when the backend call fails. The broker's own retained store was not affected.
- **`Storage::get_retained_matching` and `RetainedMessages::get_matching` no longer return expired retained messages** (#464). The broker's own retained store was not affected.
- **Reloading a bridge with an invalid configuration returns the error and keeps the running bridge** (#449). Before, `reload_bridge` removed the running bridge first. Bridge configuration errors no longer show their prefix twice.
- **`BridgeStats::last_error` keeps a QUIC configuration error instead of the error of a later fallback protocol** (#420). A QUIC TLS setup failure is also logged with `warn!`.
- **`BridgeStats::last_error` keeps a TLS configuration error instead of the error of a later fallback protocol** (#469). A TLS bridge (`protocol` set to `tls`, or `tcp` with `use_tls`) whose `ca_file`, `client_cert_file` or `client_key_file` does not load now reports that configuration error, as a QUIC bridge does since #420, instead of the connection error of a later fallback such as `fallback_tcp`.
- **A TLS bridge reports a certificate file that does not load even when none of its broker addresses resolve** (#491). A TLS bridge (`protocol` set to `tls`, or `tcp` with `use_tls`) read its `ca_file`, `client_cert_file` and `client_key_file` only after a broker address resolved, so with a mistyped host name or an invalid port `BridgeStats::last_error` showed the resolve error, or the error of a later fallback protocol, and the broken certificate setting stayed hidden until the address was fixed. The files are now loaded before the address is resolved, as a QUIC bridge does, and the configuration error is reported whatever the addresses.
- **About 42 or more concurrent large QUIC publishes no longer stall the connection** (#337). Streams waiting for the broker's per-connection read budget filled the fixed 1 MiB connection receive window, so the streams holding the budget could not finish. Once CONNECT is accepted, the broker now raises the connection receive window to 2 x `stream_receive_window` x (`max_concurrent_streams` + 1), 50.5 MiB with the defaults, sized from the limits its QUIC listener was built with. Before CONNECT the window stays at 1 MiB.
- **With `StreamStrategy::DataPerTopic`, publishing to more distinct topics than the broker's stream limit no longer stalls** (#338). When the limit blocks a new topic stream, the client sends that topic's packets on the control stream instead of waiting, and keeps sending them there for the rest of the connection (see #475 below). SUBSCRIBE and UNSUBSCRIBE with flow headers fall back the same way.
- **With `StreamStrategy::DataPerTopic`, a topic's messages keep their order when the client publishes to more than 100 topics** (#475). The client evicted the least recently used of its 100 cached topic streams to make room for a new topic, so a busy topic could be evicted and its next packets sent on a new stream or the control stream, which the broker reads in another task, and they could overtake packets still being read on the old stream. A topic now keeps one route for the whole connection: the first 100 topics each get their own stream (or the control stream when the broker's stream limit blocks one), and every later topic shares one of those 100 routes, picked by a hash of the topic. The filter of a single-filter `subscribe` counts as a topic and takes one of the 100 while any is free, wildcard filters included. `QuicStreamManager::get_flow_id_for_topic` returns a flow only for a topic with a route of its own, and `None` for a topic on a shared route. Topic streams are no longer evicted or closed after 300 s idle, and a publish to a new topic no longer waits for a cached stream to drain. A route is replaced only when its stream has failed or its flow is discarded. Topics past the first 100 share a stream, so a large message on one of them holds up the others on that stream.
- **With `StreamStrategy::DataPerTopic` and flow headers, a subscription made with `subscribe` keeps delivering** (#476). A single-filter SUBSCRIBE goes on its topic's flow, and the broker removes a flow's subscriptions when the flow's stream ends with FIN (MQoQ §9.13). The client finished that stream when the topic was evicted from the 100-entry stream cache or had been idle for 300 s, so the subscription stopped delivering without an error. Topic streams now stay open for the connection, so the subscription lasts until it is unsubscribed. A SUBSCRIBE goes on a topic flow only while the filter has a route of its own (one of the first 100), and on the control stream otherwise, so the UNSUBSCRIBE for it goes on the same flow; a filter past the first 100 no longer shares another topic's flow. Within a connection only: after a session resume, flow ids start again from 1, see #481.

## [mqttv5-cli 0.29.19] - 2026-12-14

### Changed

- Requires mqtt5 0.56. See mqtt5 0.56.0.

## [mqtt5-wasm 2.1.16] - 2026-12-14

### Changed

- Requires mqtt5 0.56. See mqtt5 0.56.0.

## [mqtt5 0.55.0] - 2026-12-01

### Breaking

- **`BrokerConfig` has two new public fields, `max_pending_connections` and `max_connect_packet_size`**, and **`WebSocketConfig` has two, `health_path` and `allowed_origins`** (`WebSocketServerConfig` has `health_path`). None of these structs is `#[non_exhaustive]`, so code that builds one with an exhaustive struct literal no longer compiles. Code that uses `..Default::default()` or the builders, and configuration files, are unaffected.
- **A CONNECT, or an AUTH packet read before CONNACK, larger than 64 KiB is refused by default** (#285). The connection is closed without a CONNACK. A CONNECT that uses a will payload, a password or a username near the MQTT maximum of 65,535 bytes, or large authentication data, needs `max_connect_packet_size` raised (`BrokerConfig::with_max_connect_packet_size`). On QUIC, data streams and datagrams are not read until CONNACK.
- **The broker limits the connections that have not finished CONNECT to `max_clients / 4`, at least 1, across all listeners** (#285). Over the limit the listeners stop accepting until a connection finishes or ends. Set `max_pending_connections` to change it.
- **The authentication rate limit applies to the provider the broker uses, including one installed with `MqttBroker::with_auth_provider`, and to enhanced authentication and re-authentication.** With `rate_limit.enabled` on, which is the default, a broker with a custom provider now refuses an address or username after `max_attempts` failures. An application that already wraps its provider in `RateLimitedAuthProvider` is counted by two limiters, so it should stop wrapping or set `rate_limit.enabled` to false. `create_auth_provider` no longer wraps the provider it builds.
- **`AuthRateLimiter::record_attempt(addr, true)` and `record_attempt_with_username(addr, _, true)` no longer clear the address's count.** A success keeps the failures already counted for the address until they expire with their window. `record_attempt_with_username` still clears the username's count.
- **`publish`, `subscribe`, `unsubscribe`, `reauthenticate` and `client_id` on `MqttClient` no longer wait while a connect waits for its CONNACK or AUTH** (#395). `publish` at QoS 0 and `subscribe`, `unsubscribe` and `reauthenticate` return `MqttError::NotConnected`, and `publish` at QoS 1 or 2 is queued when the offline queue is on and otherwise returns `MqttError::NotConnected`. Before, they waited for up to the connect timeout.

### Added

- **`AuthProvider::authenticate_enhanced_from` and `reauthenticate_from`** take the client's address. By default they call `authenticate_enhanced` and `reauthenticate`, so existing providers compile and behave as before.
- **`WebSocketConfig::health_path`** (`with_health_path`, and `"health_path"` in a configuration file) makes the WebSocket and WebSocket TLS listeners answer an HTTP GET or HEAD for that path with `200 OK`, so a load balancer can health-check the port (#285). Unset, nothing changes.
- **`BrokerConfig::max_pending_connections` and `max_connect_packet_size`**, with `with_max_pending_connections` and `with_max_connect_packet_size`. See Breaking.

### Changed

- **The broker closes connections still in CONNECT, and connections blocked on a write, when it shuts down** (#285). A connection in the CONNECT phase at shutdown is closed without a CONNACK. After shutdown starts, a connection's writes get 1 s in all before it is closed, so a slow client may be cut mid-packet without DISCONNECT 0x8B; its QoS 1 and 2 deliveries are sent again when it reconnects. A CONNACK whose write had already started still completes.
- **A configuration reload builds a fresh rate limiter only when the rate-limit settings changed.** A reload with the same settings keeps the limiter with its counts and lockouts, and a changed setting starts empty tables.

### Fixed

- **`allowed_origins` in `websocket_config` and `websocket_tls_config` is applied**. `WebSocketConfig` had no such field, so the key documented for the configuration file was ignored and the broker accepted WebSocket connections from any `Origin`. The list is now read from the file (and set with `WebSocketConfig::with_allowed_origins`), and an upgrade whose `Origin` is missing or not in the list is refused with HTTP 403. Without the key every origin is still accepted.
- **The SCRAM broker provider keeps the state of each handshake apart by its server nonce instead of by client id**. A second connection that used the same client id while a handshake was pending was refused or discarded that handshake, so the first client's login failed. Each handshake now completes independently.
- **A QoS 2 publish past PUBREC that is still open on the backup no longer gets lost when a bridge fails back to the primary** (#418). After its 2 s wait for messages in flight, the bridge disconnected from the backup although a QoS 2 exchange had PUBREC but not PUBCOMP, so the backup held the message and the primary never received it. The bridge now waits up to one more keepalive interval for those exchanges, and if one is still open it stays on the backup and tries failback again later.
- **A subscriber that subscribes while a retained message is published gets it once** (#343). It could get it twice, once from the retained snapshot and once live.
- **A configuration change that is reloaded manually is applied once** (#428). The file watcher applied the same change again about 5 s later, so everything rebuilt on reload, such as the authentication rate limiter, was rebuilt twice.
- **A cancelled or timed-out subscribe keeps its packet identifier reserved until its SUBACK arrives or the connection is reset** (#422, MQTT-2.2.1-3). The identifier could be given to the next packet while the server had not answered, so after the counter wrapped a later subscribe could receive the late SUBACK meant for the cancelled one. A timed-out unsubscribe does the same.
- **A reserved authentication attempt that ends after its window rolled over no longer lowers the new window's count.** Attempts that run at the same time are counted apart from failures, and an attempt whose authentication future is dropped is not counted.
- **The rate limiter's tables are pruned.** `AuthRateLimiter` sweeps its address and username entries at most once per window and keeps an entry while it is inside its window or its lockout.

## [mqttv5-cli 0.29.18] - 2026-12-01

### Changed

- Requires mqtt5 0.55. See mqtt5 0.55.0.

## [mqtt5-wasm 2.1.15] - 2026-12-01

### Changed

- Requires mqtt5 0.55. See mqtt5 0.55.0.

## [mqtt5 0.54.1] - 2026-11-30

### Fixed

- **A configuration reload keeps the provider installed with `MqttBroker::with_auth_provider`**. The reload task built a new provider from the configuration file and replaced the installed one, so a broker with `with_config_file` and its own provider accepted clients the provider refused after the first reload. A broker without an installed provider still rebuilds its provider from the reloaded configuration.
- **A QoS 2 message that the backup broker had acknowledged with PUBREC is no longer lost when a bridge fails back to the primary** (#416, #417). The bridge disconnected from the backup at once, so a PUBREL cut off by the closing connection was never sent and the exchange was reported delivered. Failback now waits for the messages in flight on the backup, up to 2 s, before it disconnects.

## [mqttv5-cli 0.29.17] - 2026-11-30

### Changed

- Requires mqtt5 0.54.1. See mqtt5 0.54.1.

## [mqtt5 0.54.0] - 2026-11-29

### Breaking

- **An MQTT 3.1.1 client's connection is closed when the broker refuses its QoS 1 or QoS 2 PUBLISH** (#247, see Fixed). Before, the broker answered with an MQTT 5 PUBACK or PUBREC, which a 3.1.1 client reads as a malformed packet. A 3.1.1 client whose PUBLISH an ACL rule or a limit refuses is now disconnected, and its will is published.
- **WebSocket, TLS, WebSocket TLS and cluster TLS handshakes fail after 10 s** (#285, see Fixed). A client that takes longer to complete its handshake is disconnected, and a handshake still in progress when the broker shuts down is dropped.
- **The `mqtt5` client refuses a server AUTH whose Authentication Method differs from the one it sent in CONNECT** (#400, see Fixed). Before CONNACK, `connect` fails with `MqttError::ProtocolError`, and after it the client sends DISCONNECT 0x82. Before, the auth handler was called with the server's method.
- **`MqttClient::disconnect` returns `MqttError::NotConnected` when it stops a connect that is waiting for its CONNACK** (#278, see Fixed), and that connect fails with `MqttError::ConnectionError`. Before, `disconnect` waited until the connect finished or timed out.
- **A federated JWT connection has the roles of its own token.** The provider kept the roles of a user's latest token in one entry for the user, which each authentication replaced, so a connection was authorized with the roles of the user's latest token rather than its own, and a re-authentication on one connection changed the roles of the user's others. `authenticate_enhanced` and `reauthenticate` now return the token's roles in `EnhancedAuthResult::roles`, and the connection keeps them until it ends or re-authenticates, for its Will too, a delayed one included. A connection that relied on the roles of another connection's token is refused what its own token's roles don't allow.
- **`AuthProvider::authorize_publish`, `authorize_subscribe` and `authorize_delivery` take an `Identity` instead of a client ID and a user ID.** `Identity` holds the connection's `client_id`, `user_id` and `roles`, the roles its credentials gave it, and `Identity::new(client_id, user_id)` makes one with no roles. A provider that wraps another passes the `Identity` on unchanged. `AclManager::check_publish`, `check_subscribe` and `check_delivery` take the connection's roles after the username; pass `&[]` for none. `AclManager` loses `set_federated_roles`, `get_federated_roles`, `clear_federated_roles` and `clear_session_bound_roles`, and `FederatedRoleEntry` is removed. The roles an `authenticate_enhanced` or `reauthenticate` returns in `EnhancedAuthResult::roles`, which the broker ignored before, now reach the checks, and `CompositeAuthProvider` gives both its providers the same `Identity`: in `Or` and `And` modes, the fallback's ACL also sees the roles of a token the primary accepted.

### Added

- **`MqttBroker::ws_tls_local_addr` and `MqttBroker::cluster_local_addr`** (#387) return the address of the first WebSocket TLS listener and of the first TCP or TLS cluster listener, so a listener bound to port 0 can be found. `ws_tls_local_addr` needs the `transport-websocket` feature. Like `local_addr`, both return `None` once `run` has taken the listeners. A QUIC cluster listener has no accessor.

### Fixed

- **The `mqtt5` client checks the server's final SCRAM message in CONNACK and in a final AUTH packet**. `ScramSha256AuthHandler` verified the server signature only when it arrived in an AUTH packet with reason code 0x18, but the broker sends it in the Authentication Data of CONNACK, so the client accepted a CONNACK whatever it carried. `AuthHandler` gained `complete_authentication`, called with the Authentication Data of a successful CONNACK and of an AUTH with reason code 0x00 after a re-authentication; its default accepts, and `ScramSha256AuthHandler` refuses a missing or wrong server-final message with `AuthenticationFailed`.
- **Authentication attempts that run at the same time count against the authentication rate limit.** The broker checked the limit, waited for the authentication provider, and only then recorded a failed attempt, so connections that authenticated concurrently were all let through before the first failure was recorded. An attempt now counts when it passes the check; a success clears the count, and an attempt that ends in a provider error is not counted. Attempts beyond the limit that arrive while others are still being checked get CONNACK 0x9F (Connection rate exceeded) without a lockout, and retry normally.
- **The broker says why before it closes a connection over an AUTH 0x18 or 0x19 without an authentication method** (#369). Omitting the Authentication Method from an AUTH is a Protocol Error (section 3.15.2.2.2), but decoding an `AuthPacket` (in mqtt5-protocol) failed on such a packet, so the broker closed the connection with nothing sent. The decoder now accepts it and the receiver checks the method: after CONNACK the broker sends DISCONNECT 0x82 (Protocol Error), and before CONNACK it sends CONNACK 0x82, since no DISCONNECT may be sent there (MQTT-3.14.0-1). The `mqtt5` client still refuses an AUTH 0x18 without a method from the server with a protocol error and does not answer it. It now also treats a server AUTH with reason code 0x19 (Re-authenticate), which only a client may send, as a protocol error: DISCONNECT 0x82 after CONNACK, and `connect` fails with `ProtocolError` before it. For one that carried a method it sent 0x87 and failed with `AuthenticationFailed`. `AuthPacket::validate` and encoding are unchanged.
- **TLS no longer panics in a program that also enables rustls's default features** (#298). `mqtt5` enables rustls's `ring` feature, and a crate that depends on rustls with its default features adds `aws-lc-rs`, so rustls could not choose a process-level `CryptoProvider` and `connect` to an mqtts:// or wss:// address, a broker with a TLS, WebSocket TLS or mutual TLS QUIC listener, and a JWKS fetch panicked unless the program called `CryptoProvider::install_default()` first. Every rustls configuration the crate builds now names its provider. The TLS and WebSocket clients, the TLS acceptor and the JWKS fetch use the process-level `CryptoProvider` when a program has installed one, otherwise ring. The QUIC client and the QUIC acceptor use ring. No process-level provider is needed. A wss:// connection without a TLS configuration now builds its client configuration in the crate, from the platform's root certificates as tokio-tungstenite did.
- **The periodic storage cleanup no longer loses an inflight record written into a client directory it found empty** (#362). It removed a client's inflight directory when it found it empty, and the storage writer could create its temp file in that directory just after the removal, so the write failed and a QoS 1 or 2 flow whose record was lost was not resumed after a restart. The cleanup now asks the storage writer to remove an empty directory, and the writer does it between its own writes.
- **`MqttClient::disconnect` stops a connect that waits for its CONNACK** (#278). It took the client's state lock, which a connect holds from sending CONNECT until the CONNACK or the connect timeout, so against a server that did not answer it returned only after up to 30 s per packet, and an automatic reconnection stuck the same way delayed it too. A connect or reconnection waiting for CONNACK or AUTH now stops as soon as `disconnect` is called: once its CONNECT was sent, and unless it is stopped partway through writing an AUTH, it sends DISCONNECT (Success) so the server discards the will, closes the connection and fails with `MqttError::ConnectionError`; `disconnect` then returns `MqttError::NotConnected`, as on a client that is not connected (over QUIC after waiting at most 1 s for the DISCONNECT to be acknowledged, as a normal disconnect does), and the client stays disconnected with automatic reconnection stopped. A connect stopped partway through writing its CONNECT or an AUTH drops the connection without DISCONNECT and without flushing what the transport buffered, so the server never receives the rest of the packet. `disconnect_abnormally` stops such a connect too, without sending DISCONNECT, so the server still publishes the will. A connect waiting for CONNACK stops once it sees the `disconnect` request, even if the `disconnect` future is dropped afterwards, and does not go on to the next address; an automatic reconnection stopped this way is tried again unless the disconnect completes.
- **The broker no longer sends MQTT 5 packets to MQTT 3.1.1 clients when it refuses a PUBLISH** (#247). A refused QoS 1 or QoS 2 PUBLISH (not authorized, QoS above `maximum_qos`, a retained message over `max_retained_message_size` or `max_retained_messages`, or over `max_message_rate_per_client`) was answered with a PUBACK or PUBREC carrying a reason code and a Reason String, which a 3.1.1 client reads as a malformed packet. MQTT 3.1.1 has no way to refuse a PUBLISH (MQTT-3.3.5-2), so the broker now closes the 3.1.1 connection without answering, and the client can send the message again once it reconnects. A positive acknowledgement was not chosen because it would tell the client a message was accepted that the broker dropped. A refused QoS 0 PUBLISH is still dropped and the connection kept. Exceeding the server Receive Maximum and being taken over by another connection now also close a 3.1.1 connection without the MQTT 5 DISCONNECT, and a PUBREL for an unknown packet identifier gets a 3.1.1 PUBCOMP without the reason code. Closing the connection publishes the client's will. A QoS 2 PUBLISH resent with the DUP flag while the broker still awaits its PUBREL now gets a PUBREC before any of these checks (MQTT-4.3.3-10), on 3.1.1 and MQTT 5. Before, it was checked again: a limit or ACL rule that applied by then refused it, or the Receive Maximum closed the connection, although the broker still held the message and delivered it on PUBREL. The resend is not checked or passed to the publish event handler again, and the broker keeps the message it first accepted; before, an accepted resend replaced it. A PUBLISH without the DUP flag that reuses such a packet identifier, as a client restarted without its session state may send, still replaces the held message and goes through every check. MQTT 5 refusals are otherwise unchanged. The wasm broker behaves the same for the checks it has: it has no retained message limits and no server Receive Maximum.
- **The broker's own `$SYS` retained messages no longer count against `max_retained_messages`** (#240). They were stored past the limit (#227) but still counted, so the `$SYS` topics took up to 15 of the slots meant for clients, a small limit let no client retain anything, and how many a client could retain depended on how long the broker had been running. Only retained messages from clients, wills and bridges count now. A client's retained message on a `$SYS` topic still counts until the broker publishes to that topic. `$SYS/broker/retained/count` still reports every stored retained message.
- **One silent connection no longer stops the broker's WebSocket and TLS listeners from accepting others** (#285). Both listeners ran each connection's handshake inside their accept loop, so while one connection sent nothing, no other client could connect on that port, and a handshake that never completed held its connection for as long as the peer kept it open. Each connection's handshake now runs in its own task and fails after 10 s, on the WebSocket, TLS, WebSocket TLS and cluster TLS listeners. A shutdown drops a handshake still in progress instead of letting it open a session afterwards. After an accept error, such as running out of file descriptors, the WebSocket, WebSocket TLS, TLS, TCP and cluster listeners wait 100 ms before accepting again instead of retrying at once. A WebSocket TLS connection now takes the broker's configuration and authentication provider when its handshake completes, as the other listeners do, so a reload during the handshake applies to it.
- **The `mqtt5` client refuses a server AUTH with another authentication method, and no longer sends DISCONNECT 0x87** (#400). A server AUTH 0x18 or 0x00 whose Authentication Method was missing or differed from CONNECT's reached the auth handler (0x18) or was accepted (0x00). It is now a protocol error (MQTT-4.12.0-5): before CONNACK `connect` fails with `MqttError::ProtocolError`, and after it the client sends DISCONNECT 0x82 without calling the handler. A server AUTH with a reason code other than 0x00, 0x18 or 0x19 now gets DISCONNECT 0x82 after CONNACK; before CONNACK it still fails `connect` with `AuthenticationFailed`. When a server challenges a client that has no auth handler, or the handler aborts, the client sends DISCONNECT 0x83 (Implementation specific error) instead of 0x87 (Not authorized), which only a server may send.
- **The periodic storage cleanup no longer deletes a fresh inflight record that reused an expired record's packet identifier** (#397). The cleanup, and loading inflight records, deleted an expired record's file right after reading it, so a new QoS 2 record that the storage writer had just written to the same path could be deleted, and its flow was not resumed after a restart. The storage writer now deletes an expired record between its own writes, and only if the record on disk is still expired. A client directory emptied this way is removed one cleanup run later.
- **An ended subscribe no longer removes the pending SUBACK of another subscribe that reuses its packet identifier** (#394). A subscribe that failed, was refused or had its future dropped after its SUBACK freed the packet identifier removed whatever SUBACK was pending under that identifier, so a newer subscribe that had taken it failed at once with `MqttError::OutcomeUnknown`. It now removes only its own. Two subscribes hold the same identifier only after the identifiers wrap around, so this was rare.

## [mqttv5-cli 0.29.16] - 2026-11-29

### Changed

- Requires mqtt5 0.54. See mqtt5 0.54.0.

## [mqtt5-wasm 2.1.14] - 2026-11-29

### Fixed

- **The client resends outstanding PUBRELs in the order their PUBRECs arrived** (#304, MQTT-4.6.0-4). When a session resumed, the client resent PUBRELs in the order of the original PUBLISH packets, so PUBRECs received as 3, 1, 2 with 1 completed were resent as PUBREL 2, 3 instead of 3, 2. As in the `mqtt5` client, a PUBREL now takes its place in the resend order when its PUBREC arrives, and the outstanding PUBRELs are resent first, in PUBREC order, then the unacknowledged PUBLISH packets in their original order.
- **The client no longer sends a QoS 2 PUBLISH again after its own PUBREL, or frees send quota it never took** (#398). When a session resumed with a server Receive Maximum below the number of unacknowledged QoS 1 and QoS 2 PUBLISH packets, the client queued those it could not send yet. If the server acknowledged a queued one before the client sent it, the client later resent that PUBLISH under the packet identifier of a flow already past PUBREC, and the acknowledgement freed a slot the flow never held, so the client could exceed the Receive Maximum (MQTT-4.9.0-2). Such a flight is now taken out of the queue and counts against the Receive Maximum until it completes.
- **The wasm broker closes an MQTT 3.1.1 connection when it refuses a QoS 1 or QoS 2 PUBLISH** (#247). See mqtt5 0.54.0.

### Changed

- Requires mqtt5 0.54 and mqtt5-protocol 0.17.1. See mqtt5 0.54.0.

## [mqtt5-protocol 0.17.1] - 2026-11-29

### Fixed

- **Decoding an `AuthPacket` accepts an AUTH 0x18 or 0x19 without an Authentication Method** (#369). It failed on such a packet, so the receiver closed the connection without saying why. The receiver now checks the method; see mqtt5 0.54.0. `AuthPacket::validate` and encoding are unchanged.

## [mqtt5 0.53.0] - 2026-11-28

### Breaking

- **`ClientSession::subscriptions` is keyed by `SubscriptionKey`** (see Fixed), a filter and an optional QUIC flow id, instead of the filter alone. `ClientSession::remove_subscription`, `ClientSession::subscription_instance` and `SessionManager::remove_subscription` take the flow id; `SessionManager::update_subscriptions` and `SessionManager::get_subscriptions` use the new key; `ClientSession::subscription` looks up one subscription and `ClientSession::remove_flow_subscriptions` removes a flow's subscriptions. `ClientSession::follow_removed_subscription` and `MessageRouter::held_flow` are removed. `MessageRouter::has_flow_subscription` checks for a subscription on one flow.

### Fixed

- **The `mqtt5` client subscribes again on a resumed session when its last resubscribe was cut off** (#353). After a connection without a session, the client sends its stored subscriptions again. When that connection closed before their SUBACKs, the next connection that the server answered with Session Present 1 restored only the local callbacks, so the server never held the subscriptions and nothing was delivered for them. The same happened after `connect_with_options` with another client identifier. The client now remembers that a resubscribe has not settled, and the next connection sends the stored subscriptions, deferred-ack ones included, whatever its Session Present says. A resubscribe stays unsettled while the connection cut one of its SUBSCRIBEs off, before it was sent or before its SUBACK arrived; one the server refuses, or one the client does not send because a local check refuses it, settles.
- **A refused subscribe to a filter keeps the callback of an accepted subscription to it** (#365). A test now covers it: a second `subscribe` to a filter that the server refuses leaves the first callback in place, and it receives the filter's messages after a reconnect. The fix shipped with the change that made a failed or cancelled subscribe remove only its own callback in mqtt5 0.51.0 (see `MqttError::OutcomeUnknown` there).
- **A subscription to one filter on two QUIC flows counts against the subscription quota and is stored for each flow** (#272). The broker keeps a subscription per filter, ShareName and flow, but the `max_subscriptions_per_client` check treated a SUBSCRIBE to a filter already subscribed on another flow as an update and granted it past the limit, and the stored session kept one subscription per filter, so a resumed session restored the filter on only one of its flows. The quota now counts a new flow's subscription and the stored session keeps one per filter and flow. Sessions stored before keep loading as they did; a flow's subscription is stored under its filter followed by a NUL character and the flow id. Versions from 0.49.0 drop such a subscription at recovery, as they do every flow-bound subscription; an older version restores it as a filter that contains a NUL, which matches no topic.
- **A client that connects again with the same client id keeps its message rate and bandwidth limits.** The broker kept a client's limit counters in one entry per client id, and the connection that was replaced removed that entry when it closed, so the new connection was not limited; a new connection also reset the counters. The entry now stays until the last connection with that client id has closed.

## [mqttv5-cli 0.29.15] - 2026-11-28

### Changed

- Requires mqtt5 0.53. See mqtt5 0.53.0.

## [mqtt5-wasm 2.1.13] - 2026-11-28

### Fixed

- **The wasm broker resolves inbound Topic Aliases** (#249). It advertised a Topic Alias Maximum but routed an aliased PUBLISH as received: the alias reached subscribers, and a PUBLISH with an empty topic went out with no topic, so a subscriber read it on whichever topic it last saw for that alias. Each connection now accepts aliases up to the maximum it was given in CONNACK (MQTT-3.3.2-12), maps an alias to its topic, resolves an empty topic from the alias, checks authorization and routes on that topic, and removes the Topic Alias before delivery (MQTT-3.3.2-11), as on the native broker. Alias 0, an alias above the advertised maximum, or an unknown alias with an empty topic gets DISCONNECT with Topic Alias Invalid, and an empty topic without an alias gets DISCONNECT with Protocol Error.

### Changed

- Requires mqtt5 0.53. See mqtt5 0.53.0.

## [mqtt5 0.52.0] - 2026-11-27

### Breaking

- **`MqttClient::set_tls_config` returns `Result<()>`** (see Fixed). It returns an error when the certificate, key or CA does not load, or when only one of the certificate and key is given; handle it, or a build with `-D warnings` fails on the unused `Result`.

### Fixed

- **`MqttClient::set_tls_config` reports a certificate, key or CA that does not load, or a certificate or key given without the other** (#288). It logged the error and returned, so the caller could not tell, and the client kept the configuration it had before. An error now leaves the stored configuration in place and is returned. A certificate given with a CA but no key, which was accepted with the certificate ignored, is now an error too. The CLI (`pub`, `sub` and `bench`) fails with that error, and a QUIC bridge whose `ca_file`, `client_cert_file` or `client_key_file` does not load records it in `BridgeStats::last_error`.

## [mqttv5-cli 0.29.14] - 2026-11-27

### Fixed

- **`mqttv5 pub`, `sub` and `bench` fail when `--ca-cert`, `--cert` or `--key` does not load, and `bench --mode connections` fails before it starts its workers** (see mqtt5 0.52.0).

### Changed

- Requires mqtt5 0.52. See mqtt5 0.52.0.

## [mqtt5-wasm 2.1.12] - 2026-11-27

### Fixed

- **The wasm broker answers an AUTH with another authentication method after CONNACK with DISCONNECT Protocol Error** (#358). It sent DISCONNECT with Bad Authentication Method, which is not a DISCONNECT reason code (MQTT-3.14.2-1). During the authentication that a CONNECT starts, such an AUTH still gets a CONNACK with Bad Authentication Method. On an MQTT 3.1.1 connection, which has no DISCONNECT from the server, an AUTH now closes the connection with nothing sent.
- **A wasm broker re-authentication can be started again before it completes** (#358). An AUTH with Re-authenticate sent during an unfinished re-authentication got DISCONNECT with Protocol Error. It now starts a new exchange, since a client may start a re-authentication at any time after CONNACK (MQTT-4.12.1-1), as on the native broker.

### Changed

- Requires mqtt5 0.52. See mqtt5 0.52.0.

## [mqtt5 0.51.1] - 2026-11-26

### Fixed

- **A quics:// connect whose certificate is refused returns within 2 s** (#372). The client opens every address a name resolves to at once and waited for all of them, so `quics://localhost` to a broker on 127.0.0.1 alone, with a CA that did not sign its certificate, returned the error only after the unanswered `[::1]` attempt reached the QUIC connect timeout (30 s by default). When the QUIC handshake on one address fails with a TLS alert, the connect now waits at most 2 s more for the other addresses, then returns that refusal; an address that connects within that time is still used, in case a name's addresses lead to different servers.

## [mqttv5-cli 0.29.13] - 2026-11-26

### Fixed

- **`mqttv5 bench --mode hol-blocking` sends each topic's QoS 1 and QoS 2 messages in order.** Each publish ran in a task of its own, so a topic's messages raced for the connection: in a 2 s unpaced run over a local TCP connection, 3.7% of QoS 1 and 5.8% of QoS 2 messages arrived after a later message on their topic. Each topic now writes its publishes one after another with `begin_publish` and keeps up to `--inflight` of them waiting for their acknowledgement.

### Changed

- Requires mqtt5 0.51.1. See mqtt5 0.51.1.

## [mqtt5 0.51.0] - 2026-11-26

### Breaking

- **An empty client identifier in the options of `connect_with_options` or `connect_with_tls_and_options` asks the server to assign one** (see Fixed, #301). Before, the options' identifier was ignored, so the client sent its own identifier (the one it was created with, or one the server had assigned), and with `with_clean_start(false)` resumed that session. The options are kept when the connect fails (a CONNACK with an error reason code, a network error or the `with_connect_packet_timeout` timeout; only a cancelled connect, for example one dropped by `tokio::time::timeout`, puts the previous identifier back), so a later `connect` or `connect_with_tls` also sends an empty identifier. Over MQTT 3.1.1 the server does not report the identifier it assigns, so `client_id()` is then empty and every later `connect`, `connect_with_tls` and automatic reconnection sends an empty identifier. `ConnectOptions::default()` has an empty identifier. To keep the identifier now, pass `client_id()` in the options, read before the first such connect.
- **`BridgeConfig` gains the public field `outbound_queue_capacity`** (see Fixed). A struct literal that names every field no longer compiles; add the field or start from `BridgeConfig::new`. Configuration files that leave it out get the default of 1000.
- **`RoutableMessage`, `QueuedMessage` and `InflightMessage` gain the public field `received_at_ms`** (see Fixed, #325). A struct literal that names every field no longer compiles: give it the time the broker received the message, in Unix milliseconds (`mqtt5::broker::storage::unix_millis_now()` for a message received now). `QueuedMessage::remaining_expiry_interval` and `InflightMessage::remaining_expiry_interval` return `Some(0)` once the interval has passed instead of `None`, and `QueuedMessage::to_publish_packet` then carries a Message Expiry Interval of 0 instead of none.
- **`BridgeConnection::forward_message` is no longer `async`, and it and `BridgeManager::handle_outgoing` return nothing.** Forwarding only queues the message, never waits for the remote and cannot fail; drop the `.await` on `forward_message` and the error handling on both.
- **`QuicStreamManager::get_flow_id_for_topic`, `has_flow_stream` and `close_all_streams` are no longer `async`.** They only read or clear the manager's stream tables, which are now held under a synchronous lock so that a packet can be committed to a stream without waiting; drop the `.await` at call sites.
- **The `SessionState` and `FlowControlManager` methods that work on the outbound in-flight tables are no longer `async`.** On `SessionState`: `get_unacked_publishes`, `get_unacked_pubrels`, `outbound_replay`, `outbound_stage`, `discard_outbound_state` and `allocate_packet_id`. On `FlowControlManager`: `reset_for_connection`, `finish_replay`, `claim_send_quota`, `try_acquire_send_quota`, `register_send`, `acknowledge`, `in_flight_count`, `set_receive_maximum`, `get_expired` and `cleanup_expired`. The tables of unacknowledged PUBLISH and PUBREL packets and of packets holding send quota are now held under synchronous locks, so the packet reader settles an acknowledgement without queueing behind publishes being sent on the same connection; drop the `.await` at call sites.
- **`KeepaliveConfig` loses `lock_retry_attempts`, `lock_retry_delay_ms` and `with_lock_retry`** (in mqtt5-protocol), along with the `DEFAULT_LOCK_RETRY_ATTEMPTS` and `DEFAULT_LOCK_RETRY_DELAY_MS` constants. The keepalive task no longer retries a lock to send PINGREQ: it commits the PINGREQ to the connection's send buffer like any other packet, so the settings had no effect. Remove them from struct literals and builder chains.

### Added

- **`MqttClient::begin_publish` returns once the PUBLISH is written and hands back a `PublishHandle` for its outcome**. `publish_with_options` returns only after a QoS 1 or QoS 2 message is acknowledged, so keeping several in flight meant publishing from separate tasks, and those tasks reached the connection in any order, reordering the messages on a topic. `begin_publish` waits for send quota when the server's Receive Maximum is reached, writes the message and returns, so calls made one after another from one task keep up to Receive Maximum messages in flight and write them in call order. The handle settles with the PUBACK or PUBCOMP, or with `PublishRejection::Refused` for an error reason code; a QoS 0 handle is already settled. A message published while disconnected with offline queueing enabled is queued, as with `publish_with_options`.
- **`MqttError::OutcomeUnknown` reports a request that was sent but not acknowledged** (added in mqtt5-protocol). `subscribe`, `subscribe_with_options`, `subscribe_with_ack` and `unsubscribe` return it when the connection closes after the SUBSCRIBE or UNSUBSCRIBE was committed to it and before the SUBACK or UNSUBACK arrived, and `reauthenticate` when the connection closes before the AUTH was written. The server may or may not have applied the request. `NotConnected` from these calls now always means the packet was not sent: before, a SUBSCRIBE interrupted by `disconnect` could return it after the packet had reached the server, and one whose connection closed before the SUBACK returned `ProtocolError("SUBACK channel closed")`. A subscription with an unknown outcome keeps no callback and is not restored on a reconnect; an UNSUBSCRIBE removes the filter's callbacks and stored subscription once it is committed, and leaves them in place when it returns `NotConnected`. `subscribe` returns `Ok` and keeps its callback only once the SUBACK grants the subscription. A subscribe that fails or is cancelled, for example by a timeout around it, keeps nothing locally: no callback, even when it was cancelled before its SUBSCRIBE was sent, and no subscription for a reconnect to restore, where before a subscribe cancelled while waiting for its SUBACK was sent again and received messages after a reconnect. If its SUBSCRIBE was sent, the server may still hold the subscription. A subscribe that fails or is cancelled no longer removes the callback of an earlier subscription to the same filter, and a `subscribe_with_ack` filter delivers to the callback of its newest call: one that fails or is cancelled leaves delivery with the newest remaining callback and does not change the order in which wildcard filters are matched, a granted one drops the older ones, and an `unsubscribe` removes them all. A subscribe registers its callback when its SUBSCRIBE is committed, still before any SUBACK or retained message can arrive, so an `unsubscribe` committed while the subscribe was still waiting to be sent no longer removes the callback of a subscribe the server then grants. A `subscribe_with_ack` stores its subscription for a reconnect when the SUBSCRIBE is committed, so an `unsubscribe` committed while it waits for its SUBACK removes it, where before the SUBACK added it back and a reconnect without a session subscribed the filter again. Subscribes and unsubscribes of the same filter made at the same time from different tasks change the client's callbacks and stored subscriptions in the order their packets are committed, so the client keeps a callback for every subscription the server ends up holding and a reconnect restores exactly those.

### Fixed

- **A message the broker sends counts the time it has waited in the broker against its Message Expiry Interval** (#325, MQTT-3.3.2-6). A QoS 1 or 2 delivery that was not acknowledged went back to the session's queue with the interval it was sent with and a clock started at the disconnect, so its resend carried almost the whole interval again: a 10 s message resent 4 s after the broker received it said 9 instead of 6. A message waiting behind a full Receive Maximum window was sent with the interval it arrived with, however long it waited, and was sent even after the interval had passed. Each message now carries the time the broker received it, in its queue entries and its stored in-flight records, and every PUBLISH the broker sends, a resend included, carries the interval minus the whole seconds since then. A message whose interval passes before its delivery starts is dropped, except that a message published with an interval of 0 is still sent to a connected subscriber when it does not wait in the subscriber's queue, as before; a resend whose interval has passed is still sent, with an interval of 0. Queue entries and in-flight records stored by an earlier version have no receive time and count from the time they were queued or stored, as before. This applies to the native broker and to the `mqtt5-wasm` broker.
- **A full per-client queue keeps a resend that has started** (#326). When `max_queued_messages_per_client` or `max_queued_bytes_per_client` was reached, the native broker dropped the oldest queued message, and the oldest were the QoS 1 and 2 deliveries that a disconnected client had not acknowledged, which the session must resend with DUP and their packet identifiers (MQTT-4.4.0-1). With a limit of 1, a client that reconnected after one new message arrived got only the new one. The queue now drops the oldest message whose delivery has not started, so a new message that arrives while the queue holds only resends is the one dropped. The `mqtt5-wasm` broker resent such deliveries from its stored in-flight records and was not affected.
- **Unsubscribing a filter no longer removes the callback of a shared subscription to the same filter** (#336). The client stored the callbacks of `$share/g/a/b` and `a/b` under the same key, so unsubscribing one removed the callback of the other, which stayed subscribed on the broker and received messages that no callback got. The same held for `subscribe_with_ack` and `register_ack_callback` callbacks in the `mqtt5` client, where subscribing to the second filter also replaced the first one's callback, and for the `mqtt5-wasm` client, where subscribing to the second filter replaced the first one's callback as well. Each filter now keeps its own callback, and a message still reaches the callbacks of every filter that matches its topic; for `subscribe_with_ack` one callback receives it, as before.
- **A SCRAM-SHA-256 re-authentication can be started again before it completes** (#316). A new AUTH 0x19 sent after the server-first message was taken as the client-final message of the unfinished exchange, and the broker disconnected the client with 0x87 (Not authorized). It now starts a new exchange, since a client may start a re-authentication at any time after CONNACK (MQTT-4.12.1-1).
- **The broker says why before it closes a connection over an AUTH it refuses** (#318). After CONNACK, an AUTH on a connection that did not use enhanced authentication (MQTT-4.12.0-7) or an AUTH 0x00 without an authentication method closed the connection with nothing sent; they now get DISCONNECT 0x82 (Protocol Error). An AUTH there with another authentication method got DISCONNECT 0x8C, which is not a DISCONNECT reason code (MQTT-3.14.2-1) and which the `mqtt5` client rejected as malformed; it now gets DISCONNECT 0x82 too. Before CONNACK, where no DISCONNECT may be sent (MQTT-3.14.0-1), an AUTH 0x19, or an AUTH 0x00 without an authentication method, closed the connection with nothing sent, an AUTH with an unexpected reason code got DISCONNECT 0x82, and one with another authentication method DISCONNECT 0x8C. They now get CONNACK 0x82, and CONNACK 0x8C (Bad authentication method) for another method. An AUTH 0x18 or 0x19 without an authentication method is malformed, and the broker still closes the connection on it with nothing sent (#369).
- **A QUIC client connects to an IPv6 address** (#315). `QuicTransport` always bound its local endpoint to `0.0.0.0:0`, so a `quic://` or `quics://` connection to an IPv6 address, a QUIC bridge to one included, failed with `invalid remote address`. It now binds to the unspecified address of the server address's family. A `quic://` or `quics://` URL with an IPv6 address also passed the address with its brackets as the server name, which was refused as invalid; `quics://` now checks the certificate against the address, and `quic://`, which verifies nothing, uses `localhost` as it does for an IPv4 address. Since a QUIC server that does not listen on an address never answers there, a `quic://` or `quics://` connection to a name that resolves to several addresses, as `localhost` resolves to `::1` and `127.0.0.1`, now opens a connection to each at once, sends CONNECT on the first that completes and closes the others, instead of waiting the whole connect timeout on an address nobody answers. If that CONNECT fails, the client opens new connections to the addresses it has not tried, in the same way. A bridge's failback probe also tries every address and protocol at once.
- **mqtts:// and quics:// connect to a link-local IPv6 address with a zone id** (#300), such as `mqtts://[fe80::1%lo0]:8883` or `mqtts://[fe80::1%1]:8883`. The client used the host with its zone id as the TLS server name, which is not a valid name, so the connection failed with `Invalid server hostname` before the handshake. The certificate is now checked against the address without its zone id, and an IP address is still never sent as SNI. A zone named by its interface, such as `%lo0`, also failed to resolve, since the client resolved the host with its brackets; it now resolves it without them. A TLS bridge to such an address had both failures and now connects too.
- **The `mqtt5` client stops reconnecting after the server disconnects it with a reason another attempt cannot fix** (#317). When the server accepted the CONNECT and then sent DISCONNECT with Not authorized, the client treated it as a lost connection and reconnected with the same credentials about once a second, and since each accepted CONNACK reset the attempt count, `max_attempts` never ended it. A DISCONNECT with Not authorized, Bad user name or password, Banned, Bad authentication method, Client Identifier not valid or Unsupported Protocol Version now ends automatic reconnection as a CONNACK refusal with the same code does: the client sends no further CONNECT and fires `ConnectionEvent::ReconnectFailed` with `MqttError::ServerDisconnect` and the reason code. Other reason codes, such as Server shutting down, still reconnect. The bridge reconnects on its own and is unchanged. The `mqtt5-wasm` client is unchanged.
- **The `mqtt5` client no longer restores a subscription the server refused** (#323). It stored each subscription for restoring before the SUBACK arrived, so a filter the server refused, or whose SUBACK never came because the connection ended or the wait timed out, was subscribed again after a reconnect without a session, although `subscribe` had returned an error and dropped its callback. A subscription is now kept for restoring only if its SUBACK grants it; accepted subscriptions are still restored.
- **A QUIC connect that resumes with early data returns within its connect timeout** (#291). With a session ticket for the server, the client awaited the server's answer to its 0-RTT attempt with no time limit, so a connect to a server that had gone away ignored the timeout set with `set_quic_connect_timeout`: with 1 s, it had not returned after 10 s. The connect timeout now bounds the whole QUIC connect, 0-RTT or 1-RTT, up to the opening of the control stream, and a connect that exceeds it fails with `MqttError::Timeout`.
- **A broker with file storage no longer fails to start when it expires a session that has in-flight messages.** At startup the broker removes the in-flight records of sessions that expired while it was stopped, and the storage writer deletes their directories in the background. When that happened while the startup cleanup was listing the same directory, the listing failed and `run()` returned `Failed to read directory .../inflight/<client id>`. A directory that is gone now counts as empty, also when in-flight messages are loaded for a client.
- **`MqttClient::connect_with_options` and `connect_with_tls_and_options` connect with the client identifier in the options they are given** (#301, #307). The CONNECT carried the identifier the client was created with, and the call succeeded. It now carries the options' identifier, on the first connection and on automatic reconnections, and `client_id()` returns it; a connect that is cancelled puts back the previous one. When the identifier changes, the client treats the connection as one without a session, whatever the server's Session Present says: it drops the inbound QoS 2 state held for the previous identifier, handles unacknowledged publishes as it does when the server holds no session, and subscribes again, so a message the server queued for the new identifier is not dropped as a duplicate and subscriptions keep delivering. An empty identifier in the options asks the server to assign one, also after it assigned one before; pass `client_id()` to resume that session. `connect_with_tls_and_options` now refuses `with_deferred_ack(true)` options that `connect_with_options` refuses, such as one without a persistent session (#293); it connected with them. Both paths check the options before they replace the client's own, so refused options are no longer kept for later connections. Enhanced authentication through `connect_with_tls_and_options` (#292, #306) already took the method from the options; a test now covers it.
- **A first connect that times out opening its transport starts reconnection** (#299). `MqttClient` wrapped a TCP, TLS or QUIC transport timeout in `MqttError::ConnectionError("TLS connect failed: Timeout")`, and the classifier, which finds a timeout in that variant only by the words "timed out", counted it as not recoverable, so a TLS handshake that timed out on a first connect left no reconnection running, while a refused connection was retried. These timeouts are now returned as `MqttError::Timeout`, which is recoverable, as the WebSocket transport's already were. Code that matched the message text of these timeouts needs to match `MqttError::Timeout` instead.
- **`MqttClient::is_connected` returns while a connect waits for its CONNACK** (#278). It took the client's state lock, which a connect holds from sending CONNECT until the CONNACK or the connect timeout, so it waited up to 30 s per packet behind a server that did not answer. It now reads the connection flag directly. Other calls, `disconnect`, `publish` and `subscribe` among them, still wait for a connect in progress.
- **A bridge publishes to the remote broker in the order messages reach it.** Each outgoing message was published from a task of its own, so the remote broker received messages on a topic out of order, and messages held while the bridge was disconnected were flushed out of order and could be overtaken by newer ones. A bridge now has one outbound queue, in arrival order, that a single task publishes with `MqttClient::begin_publish`, keeping up to the remote's Receive Maximum in flight; while the bridge is disconnected the messages wait in that queue and are published in order once it reconnects. Routing a message the bridge forwards never waits for the remote: when the queue holds `outbound_queue_capacity` messages (1000 by default, at least 1) the oldest is dropped with a warning, as the separate queue for a disconnected bridge did, which it replaces, so two brokers that bridge to each other cannot block one another. `QoS` 2 messages that the remote lost with its session are published again in the order they were first sent, before the messages queued after them (#335); when the queue is full the oldest waiting messages are dropped. A message forwarded while all 65535 packet identifiers are in use waits for one instead of being dropped. Order holds among messages forwarded at the same QoS, and after a reconnect a `QoS` 0 message no longer reaches the remote before `QoS` 1 or 2 messages that are being resent (see the `mqtt5` client fix below). Over QUIC with `quic_stream_strategy` set to `DataPerPublish`, or for `QoS` 0 messages sent as datagrams, each PUBLISH travels separately and the remote can still receive them in a different order. With `DataPerTopic`, the resent PUBLISH packets travel on the control stream and new ones on the topic's stream, so after a reconnect the remote can still receive a new message before a resent one.
- **A `QoS` 0 message published after a reconnect no longer overtakes what the `mqtt5` client resends.** After a reconnect, the client sent a new `QoS` 0 PUBLISH at once while it was still resending unacknowledged `QoS` 1 and 2 packets and flushing its offline queue, so the server could receive it before them. A `QoS` 0 publish now waits until those are written, also while the server's Receive Maximum holds them back and only acknowledgements free room. It waits for at most the 30 s backpressure timeout, as a `QoS` 1 or 2 publish waiting for send quota does, and then fails with `FlowControlExceeded` without being sent. It also stops waiting when the connection ends. Over QUIC the order holds only where the new PUBLISH uses the control stream like the resends do: with `DataPerTopic` or `DataPerPublish`, or when it is sent as a datagram, the server can still receive it first. The `mqtt5-wasm` client is unchanged.
- **A bridge can subscribe to a remote broker that does not support Subscription Identifiers** (#329). The bridge put a Subscription Identifier on every SUBSCRIBE to the remote, so when the remote's CONNACK said Subscription Identifiers Available was false, the client refused the subscription and the bridge stopped with `SubscriptionIdentifiersNotSupported`. It now subscribes to such a remote without identifiers and routes each message by its topic. The bridge now subscribes its whole set on every connection, the way the connected remote supports, then unsubscribes the filters it subscribed on that broker and no longer wants. It subscribed only on its first connection and relied on the client to restore the subscriptions after a lost session, which the bridge's client no longer does, so it stopped receiving after a failover or a lost session moved it from a remote with identifiers to one without, a connection that ended while it subscribed stopped the bridge, and a filter the remote refused during the client's restore stayed unsubscribed without an error. A SUBSCRIBE that fails because the connection broke, or because the remote did not answer it within the client's timeout, no longer stops the bridge: it disconnects and subscribes again on the next connection. A filter the remote refuses still ends `run()` (#333), now also on a later connection, but the bridge first disconnects from the remote and reports itself disconnected, so a later `run()` connects and subscribes again; it stayed connected, and a later `run()` sent no SUBSCRIBE. An UNSUBSCRIBE that fails the same way is sent again on the next connection to that broker. A SUBSCRIBE or UNSUBSCRIBE that finds every packet identifier held by messages the client resends on a resumed session waits for one, instead of ending `run()`. On a new connection the bridge forwards its queued messages to the remote only once it has subscribed. A refusal ends `run()` also when the remote closes the connection right after refusing, or refuses the SUBSCRIBE with a DISCONNECT whose reason is Topic Filter invalid, or that shared subscriptions, subscription identifiers or wildcard subscriptions are not supported. A DISCONNECT with Not authorized during that time counts as a lost connection, since it can also answer a message the client resends on the resumed session, so the bridge reconnects. When the remote held no session, the bridge subscribes with Retain Handling 1, so the remote sends its retained messages as it would to any new subscriber. When the remote kept its session, the bridge tracks which mappings that remote has delivered retained messages to: a SUBSCRIBE asks for them (Retain Handling 0) only when a mapping it reaches has not had them from that remote, and otherwise asks for none, so a reconnect, a failover or a failback to a remote that kept the session, or that remote losing or gaining identifiers, delivers them once to each mapping, and a restarted bridge still gets them. Without identifiers a subscription reaches every mapping it covers; asking for a covered mapping's retained messages can deliver the covering mapping's again. While the bridge subscribes again on a remote that kept its session and changed whether it supports identifiers, the remote holds some subscriptions of each kind, so a message published in that time can reach a mapping twice; the bridge subscribes first to the filters the remote does not hold, so it is not missed. When the connection drops after the remote received a SUBSCRIBE but before its SUBACK arrived, the bridge cannot know whether the remote holds the subscription, so it asks for the retained messages again, and a `QoS` 1 or 2 retained message that the remote also resends with the resumed session can reach the local broker twice. So that overlapping incoming mappings don't get a message twice, it subscribes only to the remote filters no other filter covers (for `sensors/#` and `sensors/+/temp`, only `sensors/#`), each at the highest QoS among the filters it covers. Remote filters that overlap without one covering the other, such as `a/+/c` and `a/b/#`, and shared subscriptions are still subscribed separately, so a message that matches two of them can reach the local broker more than once, and the mappings of a shared subscription that overlaps another filter also get what the remote delivered through that filter, including messages its group gave to other members; the bridge logs a warning naming them when it subscribes. A local copy now takes at most the QoS of its mapping, so a mapping keeps its QoS when the filter that covers it is subscribed at a higher one, or when a remote sends one copy for overlapping subscriptions at the highest of their QoS.
- **A delivery the broker has started is completed after its Message Expiry Interval passes** (#303). When a subscriber reconnected after the interval of a QoS 1 or QoS 2 message it had not acknowledged, the broker dropped the message instead of resending it with DUP (MQTT-4.4.0-1), and for a QoS 2 message the client had answered with PUBREC it did not send the PUBREL again. The next new message then took the dropped one's packet identifier, which a QoS 2 subscriber still holding that identifier treats as a duplicate. An expired message is dropped only before its delivery starts (MQTT-3.3.2-5): a queued resend and an outbound in-flight message no longer expire, in the native and wasm brokers. They are removed when the session expires instead, also when it expires while the broker is stopped, which removes in-flight records that expired sessions left behind when their messages had no Message Expiry Interval. `QueuedMessage` gains `deadline`, and `InflightMessage::is_expired` is now false for an outbound record.
- **A QUIC client with datagrams disabled no longer advertises datagram support.** quinn enables a datagram receive buffer by default, so the client sent the `max_datagram_frame_size` transport parameter even when `QuicConfig` had datagrams off, and a server could treat it as datagram-capable; EMQX 5.10.5 closed such connections. The client now clears the receive buffer when datagrams are disabled, so the parameter is sent only when they are enabled. Because quinn sends datagrams only on a connection whose local endpoint accepts them, a raw `QuicTransport` that sends datagrams must now enable them with `with_datagrams(true)`; `MqttClient` sends datagrams only when they are enabled, so its behaviour is unchanged.
- **A QUIC client no longer loses the connection when it uses Topic Aliases with `DataPerTopic`, `DataPerPublish` or datagrams** (#310). The client sent a PUBLISH that used only a Topic Alias on a different stream or datagram than the PUBLISH that set the alias, since it picked the stream by the empty topic name or opened one per PUBLISH. QUIC orders data only within one stream and the broker keeps one alias table per connection (MQTT-3.3.2-7), so when the alias-only PUBLISH arrived first the broker closed the connection with `Topic alias 1 not found`. Mapping one alias to another topic had the same race. When PUBLISH packets can leave the control stream, the client now sends each with its full topic name and no Topic Alias, so a PUBLISH that used only an alias goes on the stream for its topic. Applications use aliases as before: the client still records the aliases it is given and resolves alias-only publishes. On those connections an alias no longer shortens the packet, so a publish is checked against the server's Maximum Packet Size with its full topic name and can fail with `PacketTooLarge` where the same alias-only publish fits over TCP. Over TCP, WebSocket, and QUIC with `ControlOnly` and datagrams off, Topic Aliases are still sent.
- **The client no longer stops reading while an acknowledgement waits behind its own publishes.** The task that reads from the connection sent each PUBACK, PUBREC, PUBCOMP and PUBREL and then waited for it to be flushed, so when several MiB of the client's own publishes were queued ahead of it, the client stopped reading until they were written. A server sending to the client at the same time, for example the messages of the client's own subscription, then blocked on its write, stopped reading the client's publishes, and both sides stalled. The reader now commits the acknowledgement or PUBREL in order and leaves its flush to a background task, so it keeps reading while the packet waits to be written. It answers an AUTH challenge the same way, without waiting for the write. A failed write of an acknowledgement, PUBREL or AUTH answer now ends the connection, with a `ConnectionEvent::Disconnected` event and a reconnect when automatic reconnect is enabled, instead of leaving the client reporting connected. Over QUIC, such a failed write also closes the QUIC connection, and so does a connection that ends while a write on the control stream is stalled, for example when the server stops reading and the client then receives a malformed packet; before, the client reported the connection closed while the QUIC connection stayed open. A failed acknowledgement write on a data flow the server opened ends the connection as well, since that acknowledgement can no longer be delivered, and the flow stops reading.
- **A packet written over TLS is flushed before the write counts as done.** The client wrote each batch into the TLS stream without flushing it, so the TLS layer could keep the end of the last record, tens of KB, until the next write. A `QoS` 0 publish then returned `Ok` while part of it had not left the client, and on an otherwise idle connection it stayed there. The client now flushes after each chunk it hands to the TLS layer, and a chunk counts as written only after its flush, so a write cancelled during a flush is finished and flushed by the next one. When a disconnect cuts a batch of packets short, the packets in the chunks already flushed count as written; only the packets in the chunk being flushed are reported as not sent, even if part of that chunk reached the server.
- **Cancelling a publish while its PUBLISH is being written no longer corrupts the connection.** The PUBLISH was written from the caller's future, so dropping that future, for example with `tokio::time::timeout` around `publish_with_options` or `begin_publish`, left part of the packet on the connection, and the next packet was written inside it. The server then read the following packets as part of the unfinished one: a later QoS 1 or QoS 2 publish returned `Ok` with a handle that never settled, and the cancelled message kept its Receive Maximum slot. The client now encodes each packet into its connection's or stream's send buffer the moment the call commits to it, after the message is stored and its quota and Topic Alias are decided, and records an alias the packet defines in the same step. Whoever writes next sends the buffer in that order, so every packet reaches the server whole and in commit order, over TCP, TLS, WebSocket, the QUIC control stream and the QUIC data streams of `DataPerTopic`, `DataPerSubscription`, `DataPerPublish` and `QuicStreamManager::send_on_flow`. A call cancelled after it committed has its packet sent as it was encoded, alias included, by the next write or by one task the client starts for it: a cancelled QoS 1 or QoS 2 publish is sent and acknowledged on the live connection instead of holding its slot until the next one, and the alias tables of client and server change in the same order. A call cancelled before it committed sends nothing and keeps nothing. A QUIC topic stream stays bound to its topic until everything committed to it is written, so a later packet for the topic cannot overtake an earlier one on a new stream; a full stream cache evicts only streams with nothing left to write, and a publish, SUBSCRIBE or UNSUBSCRIBE for a topic with no cached stream waits for a cached stream to drain instead of growing the cache past its 100 streams. This applies to `DataPerTopic` and `DataPerSubscription`. When the connection's flow control is exhausted that wait lasts until a stream drains, a cached stream fails, the connection closes or the client disconnects, so a caller that needs a bound should use a timeout. `disconnect` and `disconnect_abnormally` no longer wait behind publishes that are stuck waiting for room, for a stream or for their write on a stalled connection or stream, even while a call such as `set_queue_on_disconnect` waits to change the client's settings: a publish that has not committed its packet returns `NotConnected`, a committed `QoS` 0 publish returns once the closing connection has written its packet or dropped it, with `Ok` only when it was written, and a `QoS` 1 or `QoS` 2 message already stored is returned as queued and sent again with the session. A write still blocked one second after the connection starts closing is abandoned, with one more second for the transport's own shutdown such as the TLS close_notify, so the connection closes even when the server stops reading. A `subscribe`, `unsubscribe` or `reauthenticate` no longer blocks `disconnect` either, whether its write is stuck the same way or it is waiting for the SUBACK or UNSUBACK: one whose packet is not yet committed to the connection returns `NotConnected` and sent nothing, and one whose packet is committed waits for the write and the acknowledgement without holding up `disconnect`. A cancelled `disconnect` either had not started closing the connection, and the client stays connected and usable, or it finishes closing the connection in the background and still fires `ConnectionEvent::Disconnected`. At most 100 `DataPerPublish` streams with unsent data are open at a time. A packet on its own data stream is completed before that stream ends. Closing every stream on a reconnect or disconnect no longer waits for a stalled one, a write that fails drops what it had not sent and never counts it as written, and the buffer of a large packet is released once it is written. A publish reserves room for its packet before it stores the message or picks a Topic Alias, and waits while 1 MiB or more is already waiting to be written or reserved by other publishes on its connection or stream, so publishes that time out on a stalled link, or many that start at once, no longer pile up in memory; a publish cancelled before it commits releases its room, a waiting publish is woken as soon as less than 1 MiB is pending, and a packet larger than 1 MiB still goes through whenever less than 1 MiB is pending. A SUBSCRIBE or UNSUBSCRIBE reserves room the same way before it takes a packet identifier, and waits while its connection or QUIC topic stream holds 1 MiB or more, so subscribes and unsubscribes that time out on a stalled link no longer pile up in memory either. A `QoS` 0 publish meant for a QUIC datagram reserves room on the control stream as well, because it is written there when the encoded packet does not fit a datagram or the datagram cannot be sent, so it also waits while the control stream holds 1 MiB or more. Over WebSocket the bytes are sent in binary messages of at most 16 KiB, so a batch of packets stays within the 16 MiB frame limit of common servers, and a packet cancelled while the WebSocket sink was flushing it is still sent. Each message is flushed before it counts as written, so when a disconnect cuts a batch short, the packets in messages already flushed count as written and only the packets in the message being flushed, at most 16 KiB, are reported as not sent, even if part of that message reached the server.

## [mqttv5-cli 0.29.12] - 2026-11-26

### Added

- **`mqttv5 bench --mode hol-blocking --hol-wildcard` subscribes once per subscriber connection, to `bench/hol/#`**, instead of once per topic. The topic index in the results and in `messages.csv` comes from the received topic name, so the output keeps its columns. With `--sub-connections N` every message is received N times. The JSON config records `hol_wildcard: true` when the flag is set.
- **`mqttv5 bench --mode hol-blocking --hol-subscription-streams` subscribes with one QUIC stream per subscription**, for brokers such as EMQX that deliver a subscription on the stream its SUBSCRIBE came on. It needs a `quic://` or `quics://` URL and `--qos 0`, the default. Each subscriber connection is a minimal QUIC MQTT client inside the bench: it sends CONNECT and PINGREQ on the control stream, and for each of its topics, or once for `bench/hol/#` with `--hol-wildcard`, opens a bidirectional stream, sends a QoS 0 SUBSCRIBE on it and reads the SUBACK and the deliveries from it. `messages.csv` keeps its columns, with `stream_id` the QUIC stream a message arrived on, and latency is measured as for the other subscribers. A refused SUBACK, a subscription that takes more than 10 seconds, a stream that ends before the run does, a stream the broker opens, a delivery whose topic is not its stream's topic (or, on a `--hol-wildcard` stream, not one of the bench topics), a topic that receives no messages in the measurement window, or, with `--hol-wildcard`, a subscriber connection that receives none fails the run. The JSON config records `hol_subscription_streams: true` when the flag is set.

### Fixed

- **`mqttv5 bench --mode hol-blocking` subscribes at `--qos`**. The subscribers always subscribed at QoS 0, so with `--qos 1` or `--qos 2` only the publishers used that QoS and every message reached the subscribers at QoS 0.
- **`mqttv5 bench` latency and hol-blocking modes send each paced message at its scheduled time.** They waited with tokio's timer, which wakes up to about a millisecond late, and stamped each payload with its scheduled time, so every reported latency included that delay: a median of about 1.5 ms on a local machine. They now sleep until shortly before the deadline and yield until it passes, which costs CPU on the load host for up to 2 ms before each paced send.
- **`mqttv5 bench --mode hol-blocking` sends each topic's QoS 0 messages in order.** Every publish ran in a task of its own, and the tasks raced for the connection, so a topic's messages could leave out of sequence: between 0.3% and 1% of messages unpaced over a local TCP connection, and a few per million at a paced rate, which the trace showed as reordering the transport did not cause. A topic's QoS 0 messages are now sent one after another. This does not lower the send rate: paced runs keep their rate, and unpaced runs send at least as fast as before. QoS 1 and QoS 2 publishes still run concurrently and can still leave out of order.

### Changed

- Requires mqtt5 0.51, so `mqttv5 broker`, `mqttv5 bench` and the other commands get its fixes. See mqtt5 0.51.0.

## [mqtt5-wasm 2.1.11] - 2026-11-26

### Breaking

- **`WasmBroker::add_user` takes the password as `&str`.** A Rust caller that passes a `String` borrows it instead. The JavaScript `addUser` is unchanged.

### Fixed

- **The wasm broker keeps a burst of messages on one topic in order.** When a burst overflowed the 100 message lane, the forwarder chose at random between the lane and the queue behind it, so messages were reordered. It now empties the lanes first.
- **The wasm broker honours the client's Receive Maximum and Maximum Packet Size** (MQTT-3.3.4-9, MQTT-3.1.2-25). It sent any number of unacknowledged QoS 1 and 2 messages and packets of any size. It now holds further deliveries until one is acknowledged, and discards a PUBLISH over the client's limit, resent ones included. A delivery no longer takes a packet identifier that an unacknowledged one holds. A Receive Maximum of 0, which the specification forbids, counts as 1, as in the native broker.
- **QoS 1 and 2 messages waiting to be sent stay with the session, in order, when a wasm broker connection ends.** They were lost with the connection's lanes. They go back on the front of the session's queue for its next connection. A connection that takes the session over waits until the one it displaced has handed them back, so messages routed meanwhile come after them, as in the native broker. If that takes longer than 30 seconds, it starts delivering without them and keeps their packet identifiers free, and they follow when the displaced connection hands them back.
- **A retained message at QoS 1 or 2 no longer ends the wasm broker's connection to the subscriber.** It was sent without a packet identifier, encoding failed, and no SUBACK was sent. Retained messages now go through the forwarder, as messages routed to the client do, and are capped at the granted QoS.
- **The wasm broker honours Retain Handling 1.** A second subscribe to a filter the session already holds no longer resends its retained messages.
- **The wasm broker resends unacknowledged QoS 1 deliveries when a session resumes** (MQTT-4.4.0-1), in the order they were sent. It kept only QoS 2 deliveries. Unacknowledged QoS 1 and 2 deliveries go back on the session's queue with their packet identifiers and are resent through the client's Receive Maximum.
- **A displaced wasm broker connection stops at once.** It went on waiting for its next packet and handled that packet, so a PUBLISH from it was routed and acknowledged. An MQTT 5 client now gets DISCONNECT with Session Taken Over, as from the native broker.
- **A wasm broker re-authentication that names another user changes the user.** It kept the old user and all of its subscriptions. The connection and the stored session take the new user, the subscriptions it is not authorized for are dropped, and deliveries are checked for it. The public API cannot reach this: `WasmBroker` has no enhanced authentication.
- **The wasm broker sends nothing after its own DISCONNECT** (MQTT-3.14.4-1). The forwarder went on sending until the session was released.
- **Re-authentication on the wasm broker can take several steps.** A second AUTH was refused as outside an authentication flow. An AUTH with another authentication method now gets DISCONNECT with Bad Authentication Method, and any AUTH on a connection that did not use enhanced authentication, or with an unexpected reason code, gets DISCONNECT with Protocol Error. During the authentication that a CONNECT starts, these get a CONNACK with the same reason code instead, since nothing may precede the CONNACK (MQTT-3.14.0-1).
- **A PUBREC with an error reason code ends the wasm broker's QoS 2 delivery** (MQTT-4.3.3-4). It answered with a PUBREL. It now drops the delivery.
- **A second CONNECT on a wasm broker connection is a Protocol Error** (MQTT-3.1.0-2). It was ignored. An MQTT 5 client now gets DISCONNECT with Protocol Error and the connection ends, as with the native broker.
- **The wasm broker counts a message's time in the broker against its Message Expiry Interval** (#325). See mqtt5 0.51.0.
- **The `mqtt5-wasm` client keeps a separate callback for a shared subscription and a plain one to the same filter** (#336). Subscribing to the second filter replaced the first one's callback. See mqtt5 0.51.0.

### Changed

- Requires mqtt5 0.51 and mqtt5-protocol 0.17.

## [mqtt5-protocol 0.17.0] - 2026-11-26

### Breaking

- **`KeepaliveConfig` loses `lock_retry_attempts`, `lock_retry_delay_ms` and `with_lock_retry`**, along with the `DEFAULT_LOCK_RETRY_ATTEMPTS` and `DEFAULT_LOCK_RETRY_DELAY_MS` constants. They had no effect: the `mqtt5` client commits PINGREQ to its send buffer like any other packet. Remove them from struct literals and builder chains.

### Added

- **`MqttError::OutcomeUnknown`** for a request that was sent but whose outcome the client cannot know, such as a SUBSCRIBE whose connection closed before its SUBACK. See mqtt5 0.51.0.

### Changed

- The `ConnectionEvent::ReconnectFailed` documentation lists a server refusal by CONNACK or DISCONNECT as a reason reconnection gives up (#317).

## [mqtt5 0.50.0] - 2026-11-08

### Breaking

- **An ACL file applies with SCRAM-SHA-256 and JWT authentication.** With `auth_method` `ScramSha256` or `Jwt` (`--auth-method scram` or `jwt`), the broker ignored `acl_file`: it authorized every SUBSCRIBE, PUBLISH and delivery, so a client the ACL denied a topic could subscribe to it, publish to it and receive it. The ACL is now enforced for them as for password authentication. A deployment that set an ACL file with these methods will see the clients it denies refused.
- **A federated JWT user's roles are no longer cleared when a connection ends; `session_scoped_roles` has no effect.** Each connection's end cleared the user's session-scoped roles, which the user's other connections were still using: after a takeover, or another connection of the same user closing, a role's deny rule stopped withholding messages from them, and a federated user's Will was refused because its roles were gone before it was authorized. The roles now stay until the user's next authentication replaces them, as roles that aren't session-scoped already did. `session_scoped_roles`, `JwtIssuerConfig::with_session_scoped_roles` and `--jwt-session-scoped-roles` are still accepted, so configurations that set them still load. `FederatedJwtAuthProvider` no longer implements `cleanup_session`, and `AclManager::clear_session_bound_roles` still clears a user's session-bound roles when called.
- **An ACL's deny rules apply to each message a subscriber is sent.** A subscription was authorized once, as a filter, so with an allow rule for `data/#` and a deny rule for `data/secret/#` a client subscribed to `data/#` received `data/secret/x`. `AuthProvider` gains `checks_delivery`, false by default, and `authorize_delivery`, true by default, and `AclManager` gains `check_delivery`. `ComprehensiveAuthProvider` and `FederatedJwtAuthProvider` with an ACL now withhold a PUBLISH when a deny rule decides its topic, even if a rule that only allows writing is narrower, by the order rules are already chosen in (see `AUTHENTICATION.md`): among user rules and among wildcard rules the highest-ranked match decides, ties going to the first added, and a role deny wins over role allows, in the native and wasm brokers, retained and queued messages included. A topic no rule denies is still delivered: a read rule removed since subscribing doesn't stop a subscription. A deny rule added with `AclManager::add_rule` also applies to subscriptions already made, if it decides the topic. A configuration hot-reload of the ACL file does not reach connections already open: they keep the rules they connected with until they reconnect, for delivery as for subscribing and publishing. `AclManager::reload` and `ComprehensiveAuthProvider::reload` change the rules in place, so open connections use them at once. A withheld message is dropped: for a shared subscription it is not offered to another member of the group. It has already counted against the client's outbound rate, and recorded its payload for a change-only subscription, so the same payload isn't delivered once the rule is lifted until the payload changes. A delivery already started, sent again with DUP and its packet identifier, is still completed. A custom `AuthProvider` implements both methods to get the same check, and one that wraps another must forward them, or the check is off. `CompositeAuthProvider` in `Or` mode delivers a message that neither provider withholds; one that a provider withholds is delivered only if the other doesn't withhold it and grants reading its topic, as it would a subscription to it, so a provider with no rule for the topic doesn't outvote the other's deny.
- **A deny rule with `%u` applies to a user whose name can't be expanded into a topic.** A username containing `/`, `+` or `#` isn't expanded, which kept allow rules from matching it, and deny rules too: such a user wasn't denied by `%u/secret/#`. A username starting with `$` was expanded, so `%u/#` authorized a user named `$SYS` to subscribe to `$SYS/#`; such a name is no longer expanded either. A deny rule with `%u` now matches every topic for that user, ranked by its pattern as written, so a user rule or a higher-ranked wildcard rule still decides. A broker that allows such usernames and has such a rule will see those users refused.
- **An ACL rule grants a subscription filter only if it covers every topic the filter does.** A filter was checked as if it were a topic, so the `+` of a rule for `a/+` matched the level `#` of the filter `a/#`, and a client allowed to read `a/+` subscribed to `a/#` and received `a/b/c` and anything deeper. `a/+/#` likewise granted `a/#`, which also names `a`. A rule now matches a filter only if every topic the filter can match matches the rule, so `a/+` grants `a/+` and `a/b`, not `a/#` or `a/+/c`. Subscriptions that relied on the wider grant are refused.
- **A user's narrower rule that grants something else doesn't hide that user's deny rule.** With `alice data/# deny` and `alice data/x read`, alice could PUBLISH to `data/x`: the read rule matched best, didn't grant writing, and the check went on to the wildcard rules, which could allow it. A write rule did the same for a SUBSCRIBE, which was granted while its messages were withheld. Such a rule now leaves the decision to the best user rule below it that denies or grants what is asked, and a deny there refuses it. Wildcard rules are unchanged.
- **An ACL checks a shared subscription as the filter it subscribes to.** `AclManager::check_subscribe` compared the whole `$share/group/filter` with its rules, so a deny rule for `filter` did not apply and an allow rule for it did not either: with default allow, a client denied `secret/#` could subscribe to `$share/g/secret/x` and receive `secret/x`, and with default deny, a client allowed `open/#` was refused `$share/g/open/x`. `$share/group/` is now removed before the check, in the native and wasm brokers, also when a session's subscriptions are checked again on resume. A rule that names `$share/group/...` no longer matches that group's subscriptions, so a rule for one group needs to be replaced by a rule for its filter.
- **A quics:// connection to an IP address verifies the certificate against that address.** It verified against the name `localhost`, so any certificate from a trusted CA that named `localhost` was accepted for any IP address, including one named by a server redirect. A server reached by IP address now needs a certificate with that address in its subject alternative names, as mqtts:// already required. `MqttClient::set_quic_server_name` sets the name to verify a given host against, and `ClientTransportConfig` gains the public field `server_name` for it. A QUIC bridge now verifies its primary broker against its `tls_server_name` when it has one, which it ignored before: a bridge to an IP address with a certificate that doesn't name that address needs `tls_server_name` set to a name in the certificate. Backup brokers on another host are verified against their own host, and one on the primary's host against that `tls_server_name`.
- **`ConnectOptions` gains the public field `connect_packet_timeout`.** A struct literal that names every field no longer compiles; add the field or use `..ConnectOptions::default()`.
- **A server redirect from a connection over TLS keeps TLS.** A server reference without a scheme, the usual `host:port`, was followed over plain TCP whatever connection it redirected, so a client connected over mqtts://, wss:// or quics:// sent its CONNECT, credentials included, in the clear to the server named. A reference with mqtt://, ws:// or quic:// was followed the same way. A reference without a scheme now means TLS over TCP (mqtts://) when the connection redirected was over TLS, and plain TCP as before otherwise; a connection over TLS redirected to mqtt://, ws:// or quic:// fails. A load balancer that sends TLS clients to plain TCP backends without a scheme now needs its backends listed with their TLS addresses.
- **`connect_with_tls` reconnects automatically, with the configuration it was given.** It started no reconnection: it logged that this was not supported. A reconnection left running from an earlier `connect` went to the `host:port` that `connect_with_tls` recorded, which reads as plain TCP, and so sent the CONNECT, credentials included, in the clear. `connect_with_tls` and `connect_with_tls_and_options` now reconnect as `connect` does, which is on by default: turn it off with `ConnectOptions::with_automatic_reconnect(false)`, as a caller with a reconnection loop of its own should. As with `connect`, the reconnection holds a reference to the client, so a client dropped without `disconnect` keeps reconnecting, with its credentials. Reconnections use the configuration as it was given, not a TLS configuration stored since. A server redirect from such a connection is followed only to an mqtts:// address, which its configuration is for: a redirect to wss:// or quics:// fails.
- **`StoredSubscription`, `QueuedMessage`, `RoutableMessage`, `Subscription` and `SubscriptionRequest` have new public fields.** `StoredSubscription`, `Subscription` and `SubscriptionRequest` gain `instance`, and `QueuedMessage` and `RoutableMessage` gain `subscription_instance` (see Fixed). A struct literal that names every field no longer compiles; add the field. `SubscriptionRequest::new` and `StoredSubscription::new` set instance 0, and `QueuedMessage::new` sets no instance. A subscription with instance 0, such as one added with `MessageRouter::subscribe(SubscriptionRequest::new(...))` for a connected client, routes messages with no instance, which reach the client only if its session subscribes to a filter that matches the topic: a subscription added this way that the client's session doesn't hold no longer delivers. Make a client's subscriptions through its session, with a SUBSCRIBE. `ClientSession` gains `delivers`, `subscription_instance`, `assign_subscription_instances` and `follow_removed_subscription`, `MessageRouter` gains `held_flow`, `SubscriptionRequest` gains `with_instance`, and `QueuedMessage` gains `with_subscription_instance`.

### Added

- **`ConnectOptions::with_connect_packet_timeout` sets the limit on each packet of a connect**, 30 seconds by default, for a slow server or one that waits for a person during authentication. Time spent in an `AuthHandler` does not count.
- **17 more client conformance tests, from `crates/mqtt5/tests/conf_client_c.rs`** (#166). They cover the DISCONNECT a client sends and the close after it, AUTH reserved flags and re-authentication Reason Codes, the QoS 1 and QoS 2 sender rules, acknowledgement order and resend order after a session resumes, and Session Present 0 discarding outbound and inbound QoS 2 state. They cite 22 statements, and two more (MQTT-4.3.2-4 and MQTT-4.3.3-8) are now cited by the existing inbound acknowledgement test; 12 statements that had no test are now Tested, so 201 of 251 are. The client adapter can abort a re-authentication after a number of challenges and settle only the newest deferred acknowledgement. Five tests stay in that file: three check mqtt5 callbacks or behaviour with no statement, and two cover the replay stall below. Two duplicates of tests already in the suite are removed. Each cited rule was checked by breaking it in the mqtt5 client: 32 mutations, and every target test failed on the assertion for that rule, with more mutations for the checks and citations a later review added.

### Fixed

- **mqtts:// and a TLS bridge connect to an IPv6 address.** The address's host was used as the certificate name with its brackets, `[::1]`, which TLS refuses as a name, so `connect("mqtts://[::1]:8883")`, a redirect from a `connect_with_tls` connection to `[::1]:8883`, and a bridge with `remote_address` `[::1]:8883` and no `tls_server_name` failed with "Invalid server hostname", even with verification off. The bridge took `[` as the name. The certificate is now checked against the address without its brackets. An IPv6 address without a port, `mqtts://[::1]`, also failed, with "Invalid port"; it now gets the default port.
- **A reconnection the server refuses for good stops.** After a lost connection, a reconnection that the server refused for bad credentials, Not Authorized, Banned, a bad authentication method, an invalid client ID or an unsupported protocol version tried again with the same credentials until `max_reconnect_attempts`, forever by default. It now stops at the first such refusal and reports it with `ReconnectFailed`, as a connect refused this way already left no reconnection running.
- **A bridge on a backup broker fails back to its primary.** When the health check found the primary available again, it sent the bridge's shutdown signal, so `run()` returned while the bridge stayed on the backup; with the bridge's client no longer reconnecting by itself, nothing reconnected it after that connection dropped, and `get_stats()` went on reporting it connected. The health check now ends only the connection to the backup, and the bridge reconnects starting with the primary. The health check first probes the primary one `primary_health_check_interval` after the bridge reaches a backup, and since its probe only checks that the primary accepts a connection, a failback that ends on a backup again, for example because the primary accepts connections but refuses the bridge, doubles the wait before the next one, up to `max_reconnect_delay`. Such a primary is then tried again every `max_reconnect_delay` for as long as it refuses, and each try ends the connection to the backup. The wait goes back to the configured interval once the bridge reaches the primary or is started again.
- **A bridge keeps QoS 1 and 2 messages that were waiting for the remote's Receive Maximum when its connection ends.** A message forwarded while the remote's send quota was used up waited for quota, and when the connection ended, by a failback or by the remote dropping it, it failed with `NotConnected` and was dropped after a "publish failed" log. It is now published again, which keeps it in the bridge client's offline queue until the bridge reconnects. That queue holds up to 1000 messages or 64 MiB; a message beyond that is still dropped, with a "publish failed" error log. A `QoS` 2 message still unacknowledged when the bridge reconnects to a broker that has no session for it, such as the primary after a failback, was also lost, since the client does not resend `QoS` 2 into a new session; the bridge now publishes it again, so a receiver can get it twice if the first broker had already delivered it. `messages_sent` and `bytes_sent` now count a message once it is delivered, including one that waited in the offline queue.
- **A bridge with backup brokers, failback enabled and a zero `primary_health_check_interval` is refused at configuration.** The health check panicked as it started, so the bridge stayed on a backup for good. `BridgeConfig::validate()` now returns a configuration error for it.
- **A QUIC bridge fails back to its primary.** The health check probed the primary with a TCP connection, which a QUIC-only primary never accepts, so a QUIC bridge stayed on a backup for good. The probe now tries the protocols the bridge tried up to and including the one that reached the backup, with a QUIC handshake for QUIC that verifies no certificate and sends nothing; the failback connection that follows verifies as configured. A bridge that reached its backup over a fallback, such as a QUIC bridge with TCP-only brokers on its TCP fallback, now fails back as well, and a bridge on its backup over its main protocol does not leave it for a primary that only a fallback would reach, since the connection would reach the backup first again. The probe also tries every address the primary's name resolves to, as the connection does. It used only the first, so a bridge whose primary was given by a name such as `localhost`, resolving to `::1` before `127.0.0.1`, never failed back to a primary listening on `127.0.0.1` only.
- **A TLS bridge whose primary address does not resolve tries its backups.** The TLS configuration for each broker was built before connecting, and a failure there, such as an address that does not resolve, ended the attempt before any backup was tried. It now counts as a failed attempt at that broker only, and a TLS bridge tries every address a broker's name resolves to, as TCP and QUIC bridges do.
- **A bridge reports itself disconnected as soon as its connection is lost.** `get_stats()` went on reporting `connected` while the bridge reconnected, up to the 30 s connect timeout against an unresponsive remote.
- **A bridge with a very long `initial_reconnect_delay` no longer panics while reconnecting**, and `BridgeConfig::validate()` refuses a negative or non-finite `backoff_multiplier`, which panicked the same way. A `backoff_multiplier` below 1 keeps the wait at `initial_reconnect_delay`; a multiplier of 0 made the bridge reconnect with no wait at all.
- **A bridge keeps QoS 1 and 2 messages that wait more than 30 s for the remote's Receive Maximum.** The client's backpressure timeout ended such a publish with `FlowControlExceeded` and the bridge dropped it, while the connection stayed up. The bridge now publishes it again.
- **The `BridgeProtocol::Quic` documentation says what it does.** It said a `Quic` bridge verifies no certificate, but it connects the same way as `QuicSecure` and verifies the server certificate unless `insecure` is set. The behavior is unchanged.
- **`BridgeConnection::run()` returns the error that ends it.** When the bridge gave up connecting after `max_reconnect_attempts`, or could not set up its subscriptions, `run()` logged the error and returned `Ok(())`, although its documentation said it returns an error. It now returns that error.
- **A bridge over TCP knows it is connected again after the remote comes back.** Its client reconnected by itself as well as by the bridge's own retry loop, and usually got there first, so each attempt of the bridge failed with `AlreadyConnected`: the bridge reported itself disconnected with "Already connected" as its last error for good, and with `max_reconnect_attempts` set it gave up and stopped watching a connection that was up. The bridge's client no longer reconnects by itself on any transport, as it already didn't over TLS.
- **`connect_with_tls_and_options` uses the authentication method of the options it is given** (#306). It kept the method of the client's previous connect, so the CONNECT carried the new method while the client answered the server's AUTH as if it had none, and enhanced authentication failed with `AUTH received but CONNECT carried no Authentication Method`. Its reconnections did the same.
- **An AUTH that continues an authentication when none is in progress is a protocol error.** The broker took an AUTH with reason code 0x18 (Continue authentication) from a connected client as a re-authentication and answered it with Success; MQTT v5 starts a re-authentication with 0x19. It now closes the connection with DISCONNECT 0x82 (Protocol Error). A 0x18 that answers the broker's own AUTH, during a CONNECT or a re-authentication, is handled as before.
- **A re-authentication that changes the user changes the owner of the session.** The stored session kept the user it was first claimed by, so that user could still resume a session another user had taken over by re-authenticating, and the new user could not. The native broker now stores the new user before answering, in one step or several, and checks the session's subscriptions for that user as a resume does, dropping those it isn't authorized for, on every QUIC flow that holds them, and keeping the others on every flow. A re-authentication as the same user checks the subscriptions again too, since what the user may do can change with it, for example a federated role it no longer has. A re-authentication that names no user keeps the user and the owner. `MessageRouter` gains `unsubscribe_on_every_flow`.
- **The `mqtt5` client resends outstanding PUBRELs in the order their PUBRECs arrived** (MQTT-4.6.0-4). The `mqtt5-wasm` client still resends them in the original order. When a session resumed, the client resent PUBRELs in the order of the original PUBLISH packets, so PUBRECs received as 3, 1, 2 with 1 completed were resent as PUBREL 2, 3 instead of 3, 2. A PUBREL now takes its place in the resend order when its PUBREC arrives.
- **A resumed `mqtt5` client session no longer stalls when outstanding PUBRELs fill the Server's Receive Maximum**. The client resent unacknowledged PUBLISH and PUBREL packets in one combined order, and each PUBLISH waited for send quota. When the Server lowered Receive Maximum on reconnect so that the outstanding PUBRELs took all of it, a PUBLISH ahead of a PUBREL waited for quota that only that PUBREL's PUBCOMP could free, and nothing more was sent, including the offline queue. Outstanding PUBRELs are now resent first, in PUBREC order, then the PUBLISH packets in their original order.
- **A session removed for expiry takes its offline queue with it** (#273). With the file backend, a persistent session that expired while the broker was down was removed at the next start, but its queued messages stayed on disk and were loaded at every start, since the expiry sweep only visited clients with a stored session or a subscription. Queues left without any session, such as those of sessions removed earlier, were never visited either. The sweep now also visits every client that has queued messages, so the sweep that runs at start-up and every `cleanup_interval` removes the queue of any disconnected client with no live session, from memory and from disk. `StorageBackend` gains `queued_client_ids`, with a default that lists none. `Storage::get_session` also removes the queued messages of an expired cached session it drops.
- **A connect no longer waits forever for a server that doesn't answer** (#278). A server that accepted the connection and never sent CONNACK held `connect`, reconnections and every call that reads the client's state, `is_connected()` included. The client now gives up on an address with `MqttError::Timeout` when writing or receiving one packet of the connect takes more than 30 seconds, and tries the next address if there is one, except over `ws://`, `wss://` and AWS IoT endpoints, which don't try another address once a connection has opened. When several addresses fail, `connect` returns the last address's error. The limit applies to each packet, in both directions of an enhanced authentication, and a 33rd AUTH packet before CONNACK fails the connect without reaching the `AuthHandler`. `disconnect` and calls that read the client's state still wait while a connect is under way, for as long as its packets take, so an enhanced authentication can hold them past the limit. An `AuthHandler` that doesn't return holds `connect` and those calls, and a QUIC server that gives no stream holds `connect`.
- **`max_reconnect_attempts` ends reconnection against a server that fails the handshake** (#290). The count restarted each time a connection to the server opened, so a server that accepted connections and then failed each handshake was retried forever and `ReconnectFailed` never fired. The count now restarts when a connect succeeds and when the application makes the call, `connect_with_tls` included, so a call made after reconnection gave up, or after `disconnect`, gets its full attempts. An attempt is counted when it is about to connect, so a reconnection stopped before that by a connect, even one then cancelled, does not count it.
- **A server redirect from wss:// keeps the TLS configuration of the WebSocket configuration.** A connection that followed a redirect left out all of `ConnectOptions::with_websocket_config`, its TLS configuration included, so a client that trusted a private CA alone, or presented a client certificate, through it was redirected to a server checked against the stored TLS configuration or the system roots. A redirect now keeps that TLS configuration, still without its headers and request modifier, and a wss:// connection with one is redirected only to wss://, since it does not go with mqtts:// or quics://. It is kept only for a connection that started over wss://: one that started over another scheme and is redirected to wss:// keeps the TLS settings it had, with one difference: where those settings use the system roots, wss:// takes them from the platform's certificate store and mqtts:// from the roots bundled with the library, so that redirect can reach a server its mqtts:// connection would have refused. A broker's load balancer has one backend list for all its clients, chosen by client ID, so a list can't serve both clients of `connect_with_tls`, which accept mqtts:// alone, and wss:// clients with a TLS configuration of their own, which accept wss:// alone: those need separate brokers.
- **`disconnect` during a connection attempt leaves the client disconnected.** `disconnect` doesn't wait for a connect or reconnection still opening its transport, so one that was in a TLS or WebSocket handshake then sent its CONNECT and left the client connected after `disconnect` had returned. A connect or reconnection that is opening its transport when `disconnect` is called now gives up before sending CONNECT. A connect still waiting for another connect to finish is not stopped: it starts after `disconnect` returns.
- **A reconnection left running from an earlier connection stops when the client is asked to connect again.** A reconnection kept the address it started with and tried it again with the client's current options. After a later `connect`, `connect_with_tls` or `connect_with_tls_and_options` failed, for example because an attacker broke its TLS handshake, the earlier reconnection sent a CONNECT with the credentials given since to the earlier address, in the clear if that was mqtt://. A `disconnect` in between did not stop it, since the next connect turned reconnection on again. Each connect now stops the reconnections started before it, so there is also only one reconnection task at a time. A connect that the server refuses for good, for bad credentials, Not Authorized, Banned, a bad authentication method, an invalid client ID or an unsupported protocol version, leaves no reconnection running, and neither do options the client refuses, except invalid deferred acknowledgement options over TLS, which it doesn't check (#293). A CONNECT the options make impossible to encode, such as a username with a null character or a password over 65,535 bytes, now fails with `MqttError::Configuration` before it is sent, where it failed with `MalformedPacket` or `StringTooLong`. An initial response from the auth handler too large to send fails only that attempt, with `ProtocolError`, and a reconnection goes on. Any other failure keeps reconnecting if a reconnection was running before it, with the address and credentials of the new connect: a reset, a timeout, a close, an unexpected packet or a malformed CONNACK, a refused certificate or redirect, an address that can't be parsed, and any other refusal. A name with several addresses reports the last address's error, so a refusal from an earlier address counts as that error.
- **A cancelled connect has no effect on the connection the client had.** A connect stops the reconnection left from an earlier one. Dropped before it finished, as by a timeout around it, it left nothing to reconnect. The options, the address or TLS configuration and the stored TLS configuration it replaced, unless another has been set since, are now put back before the next connect reads them, and a reconnection that was running starts again with them. A connection it had already made stays, with a reconnection for it, and its subscriptions are sent again. A future dropped outside a Tokio runtime is undone only by the next connect.
- **A quics:// connection is never made with a QUIC configuration kept from a connection that verified nothing.** With early data on, the client keeps the QUIC configuration of its last connection and uses it again. It used it for any later QUIC connection, so a quics:// connection after a quic:// one, or after one made with insecure TLS, verified no certificate, and one made after `set_tls_config` still trusted the roots of the configuration stored before. The configuration is now kept with the settings it was built from (quics:// or quic://, insecure TLS, the stored TLS configuration, early data, flow headers, which choose the ALPN list, datagrams and the stream limit) and used again only while they are the same. Changing any of these between two connections now takes effect on the second one; before, it kept negotiating `mqtt` instead of `MQTT-next`, kept the first one's stream limit, and a client that had connected once with early data off never used 0-RTT after turning it on.
- **A resumed session no longer receives what was routed to a subscription dropped as no longer authorized.** When a session resumes, a subscription its client is no longer authorized for is dropped (#173), but messages already routed under it still reached the client: those queued while it was away (in memory or on disk), those waiting on its delivery lanes, those a connection taken over handed back, and those routed while the session was being claimed. A later SUBSCRIBE to the same filter also released them. Every subscription a session holds now has an instance number, and every message the router produces for a subscription carries that subscription's instance through the lanes, the offline queue, the queue files and what a connection taken over hands back. The broker sends such a message only if the session still holds a subscription with that instance. A delivery already started (sent again with DUP and its packet identifier) is still completed. A SUBSCRIBE to a filter the session already holds, on whatever QUIC flow, keeps its instance, so it drops nothing already routed, and an UNSUBSCRIBE, or a flow discarded, ended or expired, that removes the filter from one flow keeps it while another flow still holds it; a SUBSCRIBE to a filter the session does not hold, including one it lost on resume or removed with UNSUBSCRIBE, gets a new instance, so only what is routed after it is delivered under it. A message not routed for a subscription, such as a retained message sent on SUBSCRIBE, or queued before this change, is sent when one of the session's filters matches its topic. A subscription stored before this change gets an instance when its session is next claimed. `StoredSubscription` gains `instance`, `QueuedMessage` gains `subscription_instance` and `with_subscription_instance`, `RoutableMessage` gains `subscription_instance`, `Subscription` gains `instance`, `SubscriptionRequest` gains `instance` and `with_instance`, and `ClientSession` gains `delivers`, `subscription_instance` and `assign_subscription_instances` (see Breaking).

## [mqttv5-cli 0.29.11] - 2026-11-08

### Breaking

- `mqttv5 broker` takes the ACL changes listed under Breaking in mqtt5 0.50.0. `--acl-file` now applies with `--auth-method scram` and `jwt`, an ACL's deny rules apply to each message a subscriber is sent, a rule grants a subscription filter only if it covers every topic the filter does, and a shared subscription is checked as the filter it subscribes to.

### Changed

- Requires mqtt5 0.50, so `mqttv5 broker` gets its fixes. See mqtt5 0.50.0.
- `--jwt-session-scoped-roles` is still accepted and has no effect: JWT roles are kept until the user's next authentication replaces them.
- The ACL section of `CLI_USAGE.md` describes the order rules are chosen in.

## [mqtt5-wasm 2.1.10] - 2026-11-08

### Breaking

- **An ACL's deny rules apply to each message a subscriber is sent, and a shared subscription is checked as the filter it subscribes to**, in the wasm broker as in the native one. See mqtt5 0.50.0.

### Fixed

- **The wasm broker no longer sends a resumed session what was routed to a subscription dropped as no longer authorized.** It dropped the subscription on resume but still sent the messages queued or waiting on a lane under it, and a later SUBSCRIBE to the same filter released them too. Its forwarder now sends a message only if the session still holds the subscription it was routed for, by the native broker's rule, and a SUBSCRIBE assigns instances the same way. A QoS 2 delivery already started is still completed, since the broker sends it again on resume outside the forwarder. The wasm broker does not send a QoS 1 delivery already started again on resume.
- **The wasm broker no longer drops messages for a client while it handles a packet from that client.** The connection kept its writer for the whole time it handled a packet, including waits such as a SUBSCRIBE waiting for the session, and a message forwarded meanwhile was dropped with "writer busy, cannot forward", a QoS 2 one left in flight without ever being sent. Each write now takes the writer only while it writes.

### Changed

- Requires mqtt5 0.50.

## [mqtt5 0.49.0] - 2026-10-29

### Breaking

- **A QoS 0 message is no longer queued for an offline subscriber** (#248). Messages queued for an offline persistent session were sent at the subscription's QoS, so a QoS 0 message reached a QoS 1 subscriber as QoS 1 (MQTT-3.8.4-8). Queued messages now use the minimum of the published and granted QoS, the same as live delivery, and a message whose effective QoS is 0 is not queued, as was already the case for a QoS 0 subscription.
- **The QUIC broker keeps or removes a client flow's state by how the flow ended, and expires it** (#251). It kept the state, including the flow's subscriptions, when the flow header had `err_tolerance` 2 or more and removed it otherwise, and never expired what it kept. Following MQoQ §9.13 and §9.12, a flow ended with FIN loses its state at once, and an aborted flow keeps it for its `flow_expire_interval` and then loses it. An expire interval of 0 now means the state is removed when the flow is aborted, including when the connection closes, instead of never expiring. A flow the client reopens on a newer stream is no longer affected when the older stream ends, and a flow over the 256-flow limit is refused with FLOW_REFUSED (0xBE) instead of being served without state.
- **The QUIC broker answers the `clean` and `abort_if_no_state` flow flags and keeps flow state with the session** (#252). It served every client data flow as a new one and kept flow state per connection. Following MQoQ §9.8 and §9.15, a flow opened with `clean` 1 discards the flow's previous state and subscriptions, and one opened with `clean` 0 recovers the state the flow has. With no state to recover and `abort_if_no_state` set, the stream is stopped with ERROR_NO_FLOW_STATE (0xB3), and a second such attempt on the connection closes it with ERROR_TOO_MANY_RECOVER_ATTEMPTS (0xB3). With both flags set, the stream is stopped with ERROR_DISCARD_STATE (0xBF) and the state is discarded. Flow state now belongs to the session (MQoQ §9.13): an aborted flow, including one aborted by its connection closing, keeps its state and subscriptions for its expire interval across a reconnect or a session takeover, and loses them when that runs out, also while the client is disconnected. A connection that takes over a session no longer inherits the subscriptions of the old connection's flows with expire interval 0. Flow state is not persisted, so when the broker restores sessions at startup it drops their flow-bound subscriptions. `ClientHandler::new_with_external_packets` and `ClientHandler::with_quic_packet_tx` now take a channel of `ExternalInput`, and `ClientHandler::with_flow_closed_rx` and `ClientHandler::with_flow_registry` are removed.
- **The QUIC broker delivers flow-bound subscriptions on server flows with a server-owned flow ID** (#253). A message for a subscription made on a client data flow went out on a new server data flow (0x13) that carried the client's flow ID, which MQoQ §9.4 does not allow, since the ID's least significant bit marks who owns the flow. The broker now gives each such stream a flow ID of its own, as it already did for per-topic and per-publish streams. An mqtt5 client receiving such a message now sees that server flow's ID in `PublishPacket::stream_id` instead of the ID of the client flow it subscribed on.
- **The packets a QUIC connection makes the broker hold are bounded by `max_packet_size` across all of its streams** (#236). Each stream was checked against `max_packet_size` on its own, so a client could make the broker hold up to that much for every stream it opened at once, 256 MB each with the defaults. Complete packets waiting for the client handler were not counted either, so a connection whose handler was busy could queue about 100 of them. The control stream, client data streams and the return direction of streams the broker opens now share one budget per connection. A packet over 4096 bytes reserves its size from the budget before the rest of it is read, and keeps the reservation until the handler has processed it. While the budget is taken, readers stop reading, so QUIC flow control slows the client down. Packets of 4096 bytes or less are not reserved, so pings and acks never wait behind a large packet. A stream's read buffer also grows with the bytes that arrive instead of reserving the size the packet header announces. `ExternalInput::Packet` gains a third field that carries the reservation.
- **An MQTT 3.1.1 CONNECT with an empty client ID and CleanSession 0 is refused** (MQTT 3.1.1 MQTT-3.1.3-8). The broker accepted it and stored a persistent session under an assigned ID that a 3.1.1 client has no way to learn, so the session could never be resumed. It now answers with return code 0x02 (Identifier rejected) and closes the connection, in both the native and the wasm broker.

### Added

- **`MessageRouter::route_message_local_only_with_share_groups` routes a publish to only some shared subscription groups** (#277). `route_message` and `route_message_local_only` pick a member of every matching `$share` group, so a cluster that hands a forwarded publish to the router on several nodes delivers it once per node to each group. The new call delivers to plain subscribers as `route_message_local_only` does, but serves only the groups named in its `share_groups` set. A matching group that is not listed gets nothing, and no message is queued for its offline members. Like `route_message_local_only`, it does not forward to bridges.
- **The conformance suite can test clients** (#166). `mqtt5-conformance --client mqtt5` runs the client tests against the in-process mqtt5 client. The suite plays the broker over raw bytes and checks what the client sends and how it reacts. A client is plugged in through the `ClientSut` and `ClientUnderTest` traits, and client tests are registered with `#[client_conformance_test]`, so `conformance.toml` tracks them like the broker tests. Without `--client` the CLI runs the broker tests as before. The first 38 client tests come from `crates/mqtt5/tests/conf_client_a.rs` and cite 35 statements; 22 statements that had no test are now Tested, so 179 of 251 are. Each test was checked with a mutation of the client that breaks its rule. The 12 tests left in that file check behaviour without a numbered statement or an mqtt5-only option. One of them was named and labelled after MQTT-3.2.2-21, which is the Server Keep Alive rule, for Wildcard Subscription Available.
- **28 more client conformance tests, from `crates/mqtt5/tests/conf_client_b.rs`** (#166). They cover the PUBLISH rules a client must follow, how it answers inbound QoS 1 and QoS 2 messages, SUBSCRIBE and UNSUBSCRIBE wire format, Receive Maximum and send quota, and Session Present 0. They cite 36 statements; 10 that had no test are now Tested, so 189 of 251 are. The client adapter gains Receive Maximum, Topic Alias Maximum and Maximum Packet Size options, Response Topic, Content Type and Subscription Identifier on publish, a subscribe QoS, and deferred acknowledgements under a new `client.deferred_ack` requirement. Six tests stay in that file because they check prose without a numbered statement or mqtt5 internals, and one duplicate of a test already in the suite is removed. Some citations were corrected while porting: the checks that a client adds no properties to PUBACK, PUBREC and PUBCOMP cited the Maximum Packet Size rules (MQTT-3.4.2-2 and its siblings) and are dropped. Each cited rule was checked by breaking it in the mqtt5 client: 44 mutations, and every target test failed on the assertion for that rule.

### Fixed

- **A shared and a plain subscription to the same filter are separate subscriptions** (#268). The broker stored a client's subscriptions under the filter without its `$share/<name>/` prefix, so subscribing to `$share/g/t` replaced the client's subscription to `t` or to `$share/h/t`, and unsubscribing `$share/g/t` removed it. A client holding both got one copy of a matching message instead of one for each (section 4.8.2), and UNSUBSCRIBE removed a subscription whose filter it did not match (MQTT-3.10.4-1). Subscribing, unsubscribing, the subscription quota check and restoring a session now tell them apart by ShareName. Shared subscriptions with one ShareName and different filters, such as `$share/g/a/b` and `$share/g/a/+`, were also delivered and round robined as one group, so a message matching both reached only one of them. Each ShareName and filter pair is now its own shared subscription with its own round robin.
- **The broker closes an idle connection after 1.5 times the Keep Alive** (MQTT-3.1.2-22). It checked the keep alive once per Keep Alive period, and the read timeout restarted at each check, so a client that went silent was disconnected after twice the Keep Alive: 4 s instead of 3 s for a Keep Alive of 2 s. The wasm broker checked once a second, so it closed up to a second late, 2 s instead of 1.5 s for a Keep Alive of 1 s. Both now close the connection when 1.5 times the Keep Alive has passed since the last packet they received. The native broker now also counts from when a packet arrives: it used to count from the end of the handshake, and from when it finished handling each packet, so a slow authentication or authorization delayed the close by that long. A PINGREQ that arrives while the broker is still busy with an earlier packet is answered, not dropped by the deadline. With a Keep Alive of 0, the 300 s idle limit also counts from the last packet received, so outgoing messages no longer restart it.
- **Client IDs the broker assigns are unique across brokers and restarts** (MQTT-3.1.3-6). An empty client ID was replaced with `auto-<N>` from a counter that started at 0 in every process, so two brokers handed out the same IDs, and after a restart an unnamed client could be given the ID of a persisted session and take it over, with its subscriptions and queued messages. The broker now assigns `auto-` followed by 128 random bits in hex, and the wasm broker `wasm-auto-` followed by the same. If the random source fails, the CONNECT is refused with 0x88 (Server unavailable). A load balancer redirect now picks the backend from that same assigned ID instead of from a separate counter.
- **MQTT 3.1.1 clients get a 3.1.1 CONNACK when the broker refuses the connection**. An invalid client ID, a `cert:` client ID without a client certificate, a session owned by another user, a load balancer redirect and a failed client ID assignment were answered with an MQTT 5 CONNACK, which carries a reason code and a properties block that a 3.1.1 client reads as malformed. The wasm broker did the same for an invalid client ID, a session owned by another user and a load balancer redirect.
- **MQTT 3.1.1 CONNACKs carry a 3.1.1 return code for every refusal** (#257). A refusal with no direct 3.1.1 equivalent was encoded as the MQTT 5 value 0x87, which 3.1.1 reserves, so a 3.1.1 client refused, for example, for connecting to a session owned by another user got return code 135. Server-side and availability refusals (Unspecified error, Implementation specific error, Server unavailable, Server busy, Server shutting down, Quota exceeded, Use another server, Server moved, Connection rate exceeded) are now sent as 0x03 (Server unavailable), and Not authorized, Banned and refusals caused by the client's packet as 0x05 (Not authorized). Fixed in mqtt5-protocol.
- **A CONNECT with protocol level 2 or 3 gets a 3.1.1 CONNACK with return code 0x01** (MQTT 3.1.1 MQTT-3.1.2-2). It got an MQTT 5 CONNACK with reason code 0x84, in both the native and the wasm broker.
- **A load balancer says why it refuses an MQTT 3.1.1 client** (#259). Redirection only exists in MQTT 5, so a 3.1.1 client gets return code 0x03 (Server unavailable), but the broker logged it as redirected. It now logs a warning that the client must connect to a backend directly, in both the native and the wasm broker. The load balancer docs say that redirection is MQTT 5 only, and no longer describe the backend hash as a byte sum or as consistent hashing.
- **The conformance CLI report records each test's outcome** (#219). Every test that met its requirements was reported as `planned`. Tests are now `passed`, `failed` (with the failure message, including a failure while starting the in-process broker), `skipped` or `not_run`.
- **Conformance tests no longer require behaviour the specification leaves optional** (#222). The assigned ClientID tests are skipped for a broker with `assigned_client_id_supported = false`, the overlapping subscription tests accept a single copy carrying every Subscription Identifier, and the Session Expiry protocol error test accepts a close without DISCONNECT. Raw CONNECTs in the suite use unique ClientIDs, so parallel tests no longer take over each other's sessions (#221). New checks cover Session Present 0 when Clean Start 1 takes over a live session and RETAIN 1 on retained messages sent for a new subscription (#223). The conformance CLI docs build with `--profile conformance`, and a build with `panic = "abort"` exits with an error instead of stopping the run at the first failure (#224).
- **Every conformance test cites the statements its assertions check, and the manifest cites them back**. 85 registered tests carried IDs for statements they set up or did not check, often off by one in a run or naming a Client rule, and the manifest cited tests that did not declare the statement. Test IDs, doc comments, assertion messages and `conformance.toml` now agree, and `manifest_load` fails on a mismatch in either direction, so `known-citation-drift.txt` is gone. A test that sends a packet breaking a rule and checks that the connection closes also cites the Server's close statement (MQTT-3.1.4-1 for CONNECT, MQTT-4.13.1-1 otherwise). Six tests could not fail on a broker breaking their statement and now can: the malformed CONNECT test shut down its write half, so any server closed the connection; the Will Retain test subscribed with Retain As Published 0, which clears RETAIN anyway; and four negative delivery tests used the test client, which drops non-matching PUBLISH packets and removes a subscription locally before sending UNSUBSCRIBE. Negative delivery checks now also fail when the broker closes the connection instead of staying silent, and the unsubscribe tests check that the message published after the unsubscribe reached a second subscriber. The `$SYS` wildcard test uses the broker's own retained `$SYS` topics, under a new `sys_topics_published` capability. SUBACK and UNSUBACK are read as single packets, so bytes after them are kept for the next read. Six tests that check behaviour without a numbered MUST (unnumbered prose or a SHOULD) are plain integration tests now, and a duplicate MQTT-4.3.3-12 test is removed. 21 statements whose only test did not check them, and 4 cross-references to such tests, are Untested again.
- **Conformance tests that could fail a compliant broker, or pass a broken one, are fixed**. The Packet Identifier uniqueness test acknowledged each PUBLISH before the next, so it failed a broker that reuses a freed ID; it now holds three unacknowledged and checks only those (MQTT-2.2.1-4). The Assigned Client Identifier uniqueness test closed the first connection before the second CONNECT, so it failed a broker that reuses an ID no session holds; both connections now stay open (MQTT-3.2.2-16). The UNSUBACK test now accepts 0x8F and 0x91. The QoS 1 delivery test published at QoS 0; it now publishes at QoS 1 and checks the message arrives at QoS 1 (MQTT-3.8.4-8). The negative halves of two topic matching tests read through the test client, which drops non-matching PUBLISH packets, and now read the raw connection. The topic delivery test checks the payload again. The test client kept delivering a shared subscription locally after UNSUBSCRIBE, and now removes only the subscription made with that exact filter. The empty client ID test decodes the CONNACK instead of searching for a 0x12 byte. The keep alive tests need a new `no_server_keep_alive` requirement (`server_keep_alive = 0` in the profile), since a Server Keep Alive replaces the Client's value; they fail with a clear message if the CONNACK carries one anyway. The timeout test uses Keep Alive 6 s and waits 11 s instead of 5 s at Keep Alive 2 s, which allows a broker that checks once a second and still fails one that closes at twice the Keep Alive. `expect_publish_with_id` reads one packet at a time, so PUBLISH packets that arrive in one read are no longer lost.
- **The raw conformance client reads one packet at a time in every reader**. `read_packet_bytes`, which most raw readers use, returned whatever one socket read gave, so a packet that arrived in the same read as an earlier one was lost, and it ignored bytes an earlier framed read had kept. `expect_disconnect` ignored those bytes too, so it missed a DISCONNECT that came in the same read as a SUBACK. Both now read through the same buffer. `expect_disconnect` also passed as soon as a DISCONNECT arrived, so a broker that sent one and left the connection open passed every test requiring the Server to close the Network Connection; it now waits for the close, skipping packets until then, and fails at the timeout instead of waiting up to twice the timeout. The session takeover test checks the close with it too (MQTT-3.1.4-3), since a read that timed out on an open connection counted as closed. Bytes with a malformed Remaining Length, or a partial packet before a close, are returned to the caller instead of looking like silence.
- **Messages queued for a shared subscription whose members are all offline get the same treatment as other deliveries** (#248). They kept the publisher's RETAIN and DUP flags, so a member reconnecting could get RETAIN 1 with Retain As Published 0 (MQTT-3.3.1-12) or DUP 1 on a first delivery (MQTT-3.3.1-3).

## [mqttv5-cli 0.29.10] - 2026-10-29

### Breaking

- `mqttv5 broker` takes the broker changes listed under Breaking in mqtt5 0.49.0. A QoS 0 message is no longer queued for an offline subscriber, an MQTT 3.1.1 CONNECT with an empty client ID and CleanSession 0 is refused with return code 0x02, and the QUIC listener keeps, recovers or removes client flow state by how the flow ended and by its `clean` and `abort_if_no_state` flags.

### Changed

- Requires mqtt5 0.49, so `mqttv5 broker` gets its fixes, including random assigned client IDs, closing idle connections after 1.5 times the Keep Alive, and 3.1.1 CONNACKs for every refusal. See mqtt5 0.49.0.
- The load balancer docs in `CLI_USAGE.md` say that redirection is MQTT 5 only (#259).

## [mqtt5-wasm 2.1.9] - 2026-10-29

### Breaking

- **An MQTT 3.1.1 CONNECT with an empty client ID and CleanSession 0 is refused** (MQTT 3.1.1 MQTT-3.1.3-8). The wasm broker stored a persistent session under an assigned ID the client has no way to learn. It now answers with return code 0x02 (Identifier rejected) and closes the connection.

### Fixed

- **The wasm broker closes an idle connection after 1.5 times the Keep Alive** (MQTT-3.1.2-22). It checked once a second, so it closed up to a second late, 2 s instead of 1.5 s for a Keep Alive of 1 s.
- **Client IDs the wasm broker assigns are unique** (MQTT-3.1.3-6). It assigns `wasm-auto-` followed by 128 random bits in hex instead of a counter that started at 0 in every instance. If the random source fails, the CONNECT is refused with 0x88 (Server unavailable).
- **MQTT 3.1.1 clients get a 3.1.1 CONNACK when the wasm broker refuses them**. An invalid client ID, a session owned by another user and a load balancer redirect were answered with an MQTT 5 CONNACK, and a CONNECT with protocol level 2 or 3 got reason code 0x84 instead of return code 0x01 (MQTT 3.1.1 MQTT-3.1.2-2). Refusals with no direct 3.1.1 equivalent now carry a 3.1.1 return code (#257).
- **A load balancer says why it refuses an MQTT 3.1.1 client** (#259). It logs a warning that the client must connect to a backend directly instead of logging a redirect.

### Changed

- Requires mqtt5 0.49 and mqtt5-protocol 0.16.2.

## [mqtt5-protocol 0.16.2] - 2026-10-29

### Fixed

- **MQTT 3.1.1 CONNACKs carry a 3.1.1 return code for every refusal** (#257). A refusal with no direct 3.1.1 equivalent was encoded as the MQTT 5 value 0x87, which 3.1.1 reserves. Server-side and availability refusals are now encoded as 0x03 (Server unavailable), and Not authorized, Banned and refusals caused by the client's packet as 0x05 (Not authorized).

## [mqtt5 0.48.2] - 2026-10-19

### Breaking

- **Retained wills, and every other retained message the broker stores, are held to `max_retained_message_size` and `max_retained_messages`** (#227). The limits were checked only for a retained PUBLISH from a client, so a client could store retained messages of any size, on any number of topics, by reconnecting with a different retained will each time. The router now applies both limits under the same lock that stores the message, so they hold for every path that stores one, including wills and bridged messages. A message over a limit is still delivered to current subscribers but not stored. The broker's own `$SYS` messages are exempt, and a retained message a client sends on a `$SYS` topic is held to both limits. Limits changed by a config reload apply to clients that are already connected. A retained PUBLISH over a limit is still refused with 0x97 (Quota exceeded). A retained will over `max_retained_message_size` is refused at CONNECT, since the broker must publish a will it has accepted as retained (MQTT-3.1.2-8, MQTT-3.1.2-15): MQTT 5 clients get CONNACK 0x97, and MQTT 3.1.1 connections are closed without a CONNACK, since no 3.1.1 return code applies (MQTT 3.1.1 MQTT-3.2.2-6).

### Fixed

- **Retained and queued messages reach MQTT 3.1.1 subscribers without MQTT 5 properties in the payload** (#213). A retained message, or a message queued for an offline 3.1.1 session, was sent with an MQTT 5 properties block, which a 3.1.1 subscriber reads as the start of the payload. With the broker's `x-mqtt-client-id` user property, that put the property bytes in front of every such payload. Live delivery was already correct. The broker now encodes every outbound PUBLISH for the protocol version of the connection it is sent on.

## [mqttv5-cli 0.29.9] - 2026-10-19

### Breaking

- With `max_retained_message_size` set in the `--config` file, `mqttv5 broker` refuses a CONNECT whose retained will is larger: MQTT 5 clients get CONNACK 0x97 (Quota exceeded), and MQTT 3.1.1 connections are closed without a CONNACK. See mqtt5 0.48.2.

### Added

- Docker images built with the `opentelemetry` feature are published with an `-otel` tag suffix, such as `latest-otel`. Only those images accept the `--otel-*` broker flags.

### Changed

- Requires mqtt5 0.48.2, so `mqttv5 broker` gets its retained message fixes. See mqtt5 0.48.2.

## [mqtt5-wasm 2.1.8] - 2026-10-19

### Fixed

- **Retained and queued messages reach MQTT 3.1.1 subscribers without MQTT 5 properties in the payload** (#213). The wasm broker sent retained messages, and messages queued for an offline 3.1.1 session, with an MQTT 5 properties block, which a 3.1.1 subscriber reads as the start of the payload. It now encodes every outbound PUBLISH for the protocol version of the connection it is sent on.

## [mqtt5 0.48.1] - 2026-10-15

### Breaking

- **The broker's maximum packet size counts the whole packet** (MQTT 5 §3.1.2.26). On TCP, TLS and the QUIC control stream it counted only the remaining length, so a packet up to 5 bytes over the limit was accepted. Such a packet now closes the connection.

### Fixed

- **The QUIC broker refuses a client stream it does not support instead of closing the connection** (#207). Any client-opened bidirectional stream that was not a flow discard closed the connection with `ERROR_PROTOCOL_L0` (0xB4), including user-defined flows (0x14) and client data flows, which MQoQ §9.20 allows on bidirectional streams. A user-defined flow on a unidirectional stream was read as MQTT, so depending on its bytes it closed the connection as a malformed packet or was left open. As §9.10 describes, only the stream is now refused, and the connection stays up:
  - a user-defined flow, or a client data flow on a bidirectional stream, with `ERROR_FLOW_REFUSED` (0xBE);
  - a server data flow header, or a client data flow whose flow ID has the server bit set, with `ERROR_BAD_FLOW_ID` (0xB6);
  - a control flow header on any stream but the control stream, or a bidirectional stream without a flow header, with `ERROR_STREAM_TYPE` (0xB5).

  A refused bidirectional stream gets STOP_SENDING and RESET_STREAM with the code, a unidirectional one STOP_SENDING. Unidirectional streams without a flow header are still read as MQTT.
- **Discarding a flow now removes its subscriptions** (#207). A discard removed the flow's state but left its flow-bound subscriptions, so the broker kept delivering to a flow the client had discarded. §9.21.2 counts subscriptions as part of the flow state that §9.16 says to discard. The broker now removes them before it answers the discard with FIN.
- **Only a flow header followed directly by FIN is a discard** (§9.16). A bidirectional stream whose header carried the discard flags was treated as a discard even when MQTT data followed, and the data was dropped. Such a stream is now refused with `ERROR_FLOW_REFUSED`.
- **The QUIC broker enforces its maximum packet size on data streams and datagrams.** Only the control stream checked `max_packet_size`. A packet over the limit on a client data stream or in a datagram was read in full and delivered, whatever the limit, so a client could make the broker buffer up to 256 MB per stream by announcing a large packet. An oversized ack on a stream the broker opened only stopped that stream, so the flow's later acks were never read. The broker now refuses all of these from the fixed header and closes the connection with `ERROR_PROTOCOL_L0` (0xB4), as it does on the control stream.

## [mqttv5-cli 0.29.8] - 2026-10-15

### Changed

- Requires mqtt5 0.48.1, so `mqttv5 broker` gets its QUIC stream and maximum packet size fixes. See mqtt5 0.48.1.

## [mqtt5 0.48.0] - 2026-10-11

### Breaking

- **`ConnectOptions` has a new public field, `websocket_config`.** Code that builds `ConnectOptions` with a struct literal must add it. The field exists only with the `transport-websocket` feature, which is on by default.
- **`WebSocketConfig` has a new public field, `request_modifier`.** Code that builds `WebSocketConfig` with a struct literal must add it.
- **ALPN protocols on a `WebSocketConfig`'s TLS configuration are now offered on `wss://`.** They were ignored before. A WebSocket server negotiates HTTP, so one that advertises only `http/1.1`, as this crate's `wss://` listener does, now rejects a handshake that offers only an MQTT protocol such as `mqtt` with `NoApplicationProtocol`. `MqttClient` does not offer its stored configuration's ALPN protocols on `wss://` (for example those set with `connect_with_tls`, such as AWS IoT's `x-amzn-mqtt-ca`), since they select MQTT directly over TLS.
- **WebSocket configurations that relied on the old behavior may connect differently or fail to connect.** Because the configuration now reaches the wire:
  - A custom header that is invalid or reserved (see the next entry) used to be silently dropped. It now makes `connect` fail.
  - Every WebSocket connection, including those made by `MqttClient`, now sends a `User-Agent` header unless `WebSocketConfig::user_agent` is `None`.
- **`connect` rejects a WebSocket configuration it cannot send faithfully, before dialing.** It fails with `MqttError::Configuration` in these cases:
  - a custom header has an invalid name or value, or repeats another custom header's name (case-insensitively);
  - a custom header names one reserved for the handshake: `Host`, `Connection`, `Upgrade`, `Sec-WebSocket-Version`, `Sec-WebSocket-Key`, `Sec-WebSocket-Extensions` or `Sec-WebSocket-Accept`;
  - a custom header is `Content-Length`, `Transfer-Encoding` or `Trailer`, which would describe a body the upgrade request does not have, or a hop-by-hop or expectation header: `TE`, `Keep-Alive`, `Proxy-Connection` or `Expect`;
  - `Sec-WebSocket-Protocol` or `User-Agent` is set as a custom header instead of through its setter;
  - a subprotocol is not a valid HTTP token, or is listed more than once (RFC 6455 §4.1).
- **`MqttClient` returns WebSocket transport errors unchanged.** It wrapped every one in `MqttError::ConnectionError("WebSocket connect failed: ...")`, so a handshake that timed out was not `MqttError::Timeout` and a configuration the transport rejected was not `MqttError::Configuration`. The transport's own connection errors still start with "WebSocket connect failed".
- **`MqttClient` no longer resolves the host of a ws:// or wss:// address itself.** The handshake dials the URL's host, so the separate lookup only added a second resolution. A host that does not resolve now fails with the transport's "WebSocket connect failed" error instead of "Failed to resolve address".

### Fixed

- **`wss://` connections now use the TLS configuration on `WebSocketConfig`** (#190). With server-certificate verification on, `WebSocketTransport::connect` used tokio-tungstenite's own client configuration built from the platform's root certificates, so a CA set with `with_ca_cert_from_file` or `with_ca_cert_from_bytes` was never trusted (a server it issued failed with `UnknownIssuer`), a client certificate set with `with_client_auth_from_files` or `with_client_auth_from_bytes` was never presented, and `use_system_roots` and ALPN protocols had no effect. With verification off, the client certificate and ALPN protocols were dropped. The handshake now uses the rustls configuration `TlsTransport` builds from a `TlsConfig`, in both cases, except that `use_system_roots` adds the platform's root certificates, as a `wss://` connection without a TLS configuration already did, rather than the bundled `webpki-roots`.
- **`WebSocketConfig::with_tls_auto`, and the `with_ca_cert_*` and `with_client_auth_*` methods that call it, now accept a host name URL** (#190). They parsed the URL's host and port as a socket address, so they failed with "Invalid host/port combination" for anything but an IP address. A wss:// connection takes its server and certificate name from the URL and does not use `TlsConfig::addr`, so for a host name that is now the unspecified address `0.0.0.0` with the URL's port; set a real address before using such a config with `TlsTransport`.
- **`MqttClient` now uses its stored TLS configuration for `wss://` connections** (#190), as it already did for `mqtts://`. A CA, client certificate or key set with `set_tls_config` was ignored over WebSocket, and `set_insecure_tls(true)` replaced the stored configuration with a bare one that disables verification.
- **The WebSocket client transport now sends its configured headers, subprotocols and user agent** (#165). `WebSocketTransport::connect` built the upgrade request from a fixed set of headers and always offered `Sec-WebSocket-Protocol: mqtt`, so anything set with `WebSocketConfig::with_header`, `with_subprotocol`, `with_subprotocols` or `with_user_agent` never reached the server, and brokers that authenticate the upgrade request through custom headers rejected the connection. The request now carries every custom header, the configured subprotocols in order, followed by `mqtt` when the list does not include it (MQTT-6.0.0-3), and the user agent when one is set. The default user agent is now `mqtt5/<crate version>` instead of `mqtt-v5/0.4.0`.
- **`MqttClient` now opens one WebSocket connection per connection attempt** (#217). It repeated the whole ws:// or wss:// handshake once for every address the host name resolved to, while each handshake dialed the URL's host itself, so a refused or failed attempt to `localhost` reached the server twice.
- **The upgrade request's `Host` header now includes a non-default port** (#165), so `ws://broker:8080/mqtt` sends `Host: broker:8080` rather than `Host: broker`.

### Changed

- Custom headers are sent, and validated, in name order, so the request and the error a bad configuration reports no longer depend on `HashMap` iteration order.
- `WebSocketConfig`'s `Debug` output lists custom header names but not their values, which often carry credentials.

### Added

- **`ConnectOptions::with_websocket_config`, so `MqttClient` can send custom WebSocket handshake headers** (#165). `MqttClient` built each connection's `WebSocketConfig` from the URL alone, so its ws:// and wss:// connections could not carry custom headers, subprotocols or a user agent. The configuration set here is applied on every connection attempt, including automatic reconnects, with the URL taken from the address passed to `connect`; for wss://, its TLS configuration, when it has one, is used in place of the one stored with `set_tls_config` or `connect_with_tls`. A connection that follows a server redirect (`UseAnotherServer` or `ServerMoved`) does not use it, so its headers are never sent to a host the broker names.
- `WebSocketConfig` implements `Clone`.
- **`WebSocketConfig::with_request_modifier`, an async callback that adjusts the WebSocket upgrade request before each connection attempt** (#165). It receives the validated request and returns the one to send, so it can add values computed at connect time, such as a short-lived signed token, or replace the URI with a presigned one. Set on the `WebSocketConfig` given to `ConnectOptions::with_websocket_config`, it runs before every `MqttClient` connection attempt, including automatic reconnects. It runs within the connect timeout, and an error fails the attempt with `MqttError::ConnectionError`, logged at error level. The returned request must keep the URI's scheme, the handshake headers the transport sets, and a `Sec-WebSocket-Protocol` header that offers `mqtt`, and must not add a header `with_header` reserves; otherwise the attempt fails with `MqttError::Configuration` before dialing. Because `MqttClient` does not resolve a WebSocket address, the address passed to `connect` can name a placeholder host that the callback replaces.
- `RequestModifier` and `RequestModifierError` are exported from `mqtt5::transport`.
- `TlsConfig::client_config`, which returns the rustls client configuration a `TlsConfig` describes.
- `WebSocketConfig::build_handshake_request`, which returns the upgrade request the configuration produces.

## [mqttv5-cli 0.29.7] - 2026-10-11

### Fixed

- `pub`, `sub` and `bench` now apply `--ca-cert`, `--cert` and `--key` to `wss://` URLs. Before, they were only applied to `mqtts://`, `ssl://` and `quics://`, so a `wss://` broker with a private CA failed with `UnknownIssuer`.

### Changed

- Requires mqtt5 0.48. See mqtt5 0.48.0 for the WebSocket client changes.

## [mqtt5-wasm 2.1.7] - 2026-10-11

### Changed

- Requires mqtt5 0.48. No change to the wasm API.

## [mqtt5 0.47.3] - 2026-10-09

### Fixed

- **The QUIC broker decodes MQTT v3.1.1 packets on data streams and in datagrams** (#193). Only the control stream knew the protocol version the client connected with. A v3.1.1 SUBSCRIBE or PUBLISH on a client data stream, or a v3.1.1 PUBLISH in a datagram, was decoded as v5 and rejected, and since 0.47.2 the connection was closed with `ERROR_PROTOCOL_L0`. These readers now wait for CONNECT and decode with the negotiated version.
- **A QUIC client reads short messages on broker-opened streams at once** (#195). The client kept reading a broker-opened stream until it had 32 bytes before parsing the flow header. A flow header and a PUBLISH with no properties can be shorter than that, which is the usual case for a v3.1.1 subscriber, so the message waited until more data arrived on that stream or the connection closed. The client now parses the header as soon as it is complete.
- **A v3.1.1 client can unsubscribe** (#194). It could not decode the broker's UNSUBACK, which in v3.1.1 has no properties or reason codes, so `unsubscribe()` failed with `UNSUBACK channel closed` and the connection dropped. Fixed in mqtt5-protocol 0.16.1.

## [mqtt5-wasm 2.1.6] - 2026-10-09

### Fixed

- **The wasm broker serves MQTT v3.1.1 clients** (#193). It decoded every client packet as v5, so a v3.1.1 client's first SUBSCRIBE, UNSUBSCRIBE or QoS 1 PUBLISH was rejected and its connection dropped. A PUBLISH whose payload started with `0x00` lost that byte. Packets are now decoded with the version the client connected with.
- **The wasm client can unsubscribe over v3.1.1** (#194), through mqtt5-protocol 0.16.1.

## [mqtt5-protocol 0.16.1] - 2026-10-09

### Fixed

- **`Packet::decode_from_body_with_version` decodes a v3.1.1 UNSUBACK** (#194). UNSUBACK was decoded as v5 for every version and a v3.1.1 UNSUBACK, which is only a packet identifier, was rejected as malformed. A v3.1.1 UNSUBACK with any payload is still malformed.

### Added

- `UnsubAckPacket::decode_body_with_version`.

## [mqtt5 0.47.2] - 2026-10-08

### Fixed

- **The broker closes a QUIC connection after a malformed packet on any path** (#192). A malformed packet on the control stream ended the MQTT session but left the QUIC connection open until the idle timeout. On a client data stream only that stream was stopped, with `ERROR_IMCOMPLETE_PACKET` (0xBA), and in a datagram the packet was logged and dropped; in both cases the session carried on. A malformed packet on the control stream, a data stream or in a datagram now closes the connection with `ERROR_PROTOCOL_L0` (0xB4), as a malformed packet closes the socket over TCP. A PUBLISH to a topic name with wildcards gets the same code. Empty datagrams and datagrams whose first byte is 0x00, which MQoQ reserves for non-MQTT payloads, are still ignored. When the control stream ends for any other reason, the broker waits up to one second for the client to close the connection, so a DISCONNECT or CONNACK it has just sent is not discarded, and then closes it with `NO_ERROR` after a normal end or `ERROR_UNSPECIFIED` (0xB2) otherwise. A client that resets or finishes one of its data streams still keeps its session.

## [mqtt5 0.47.1] - 2026-10-08

### Fixed

- **`ClientConnectEvent.clean_start` reports the Clean Start flag the client sent** (#186). It reported whether a stored session was resumed instead, so a client connecting for the first time with Clean Start 0 and a session expiry was reported as `clean_start = true`. Consumers that decide session persistence from the event treated that client as clean. The wasm broker already passed the CONNECT flag. Covered for plain connects and for connects completed through multi-step enhanced authentication.

## [mqtt5 0.47.0] - 2026-10-05

### Breaking

- **Minimum supported Rust version is now 1.89** (was 1.88), for `std::fs::File::try_lock`.
- **A broker refuses to start on a storage directory another broker is using** (#179). Since 0.42.0 all session writes go to one append-only log, `<storage_dir>/sessions/sessions.log`, and nothing stopped two brokers, in one process or in two, from opening the same directory. Both then wrote and compacted the same log, so one broker's compaction could drop sessions the other had written: with two brokers on one directory, a session written through the first broker was gone after a restart. The file backend now takes an exclusive lock on `<storage_dir>/.lock` when it opens the directory and holds it until the backend is dropped, after the last connection handler has finished with storage; the OS releases it if the process exits or crashes. A second broker on the same directory fails in `MqttBroker::with_config` with `Storage directory <dir> is already in use by another broker`. Two `mqttv5 broker` processes started from the same working directory with the default `./mqtt_storage`, or sharing `--storage-dir`, now hit this error instead of sharing the directory. In-memory storage is not affected. On a filesystem where file locking is not supported (`ErrorKind::Unsupported`), the broker logs a warning and starts without the lock, as before.
- **`run_quic_connection_handler` and `run_quic_cluster_connection_handler` take a `QuicHandlerContext`** in place of their seven separate broker arguments.

### Changed

- **Graceful shutdown now waits for connection handlers.** `MqttBroker::run()` used to return while connection handlers were still writing their final session state, so those writes could still be in progress after `run()` returned. `run()` now returns once every connection handler has finished, within the existing 5 second shutdown wait; if that wait runs out it logs a warning and returns. The release point and the wait are modelled in `specs/tla/storage-lock/`.
- Graceful shutdown also waits for the `$SYS` topics task and for the bridge tasks it aborts. With bridges configured, the bridge client's connection monitor still exits a few milliseconds after `run()` returns, so the storage directory is released that much later.
- Integration tests that started brokers on the default `./mqtt_storage` in parallel now use in-memory storage.

### Fixed

- **`MqttClient::disconnect()` now stops the connection monitor at once.** The monitor only checked for a stop once a second, so after `disconnect()` it kept the client, its callbacks and anything they hold alive for up to a second. A broker with a bridge held its storage directory that long after shutdown.

## [mqttv5-cli 0.29.6] - 2026-10-05

### Changed

- Requires mqtt5 0.47. `mqttv5 broker` now refuses to start when another broker holds its storage directory.

## [mqtt5-wasm 2.1.5] - 2026-10-05

### Changed

- Requires mqtt5 0.47. No change to the wasm API; the wasm broker uses in-memory storage and takes no directory lock.

## [mqtt5 0.46.4] - 2026-10-04

### Fixed

- **Aborting the task running `MqttBroker::run()` now stops the broker** (#177). The accept loops, connection handlers and storage cleanup were detached tasks that only stopped on the graceful-shutdown signal, so aborting or dropping `run()` left the broker serving existing clients and accepting new ones. `run()` now sends that signal when it is dropped, so an abort takes the same path as graceful shutdown. The `$SYS` topics task is stopped with it, and configured bridges are stopped the same way graceful shutdown stops them, disconnecting from the remote broker.

## [mqtt5 0.46.3] - 2026-10-04

### Fixed

- **A QUIC user-defined flow (type 0x14) opened by the server no longer risks closing the connection** (part of #169). The client did not recognise the 0x14 flow header and parsed the stream as MQTT. When the application data happened to decode as a complete packet, the client treated it as a malformed packet, sent DISCONNECT and closed the whole connection. A user-defined flow carries non-MQTT data (MQoQ §9.20), so the client now refuses it: it stops the stream with ERROR_FLOW_REFUSED (0xBE), resets its send side on a bidirectional stream, and leaves the connection and other flows untouched.

## [mqtt5 0.46.2] - 2026-10-04

### Fixed

- **QoS 0 messages on a QUIC server unidirectional stream now reach `subscribe_with_ack` callbacks** (part of #169). The client passed messages from server-opened unidirectional streams only to plain `subscribe` callbacks, so a subscription made with `subscribe_with_ack` never saw them. A broker sends QoS 0 on a unidirectional stream when it delivers each publish on its own stream, as the mqtt5 broker does with `ServerDeliveryStrategy::PerPublish`.

## [mqtt5 0.46.1] - 2026-10-03

### Fixed

- **`ConnectOptions::resume_existing_session` docs overstated delivery across a restart** (part of #168). They said delivery across a restart is at-least-once. That holds for inbound messages, which the broker redelivers. Outbound publishes the previous process had not completed are not resent and may never reach subscribers, so the application has to publish them again. New tests (`qos2_resume_after_restart`) cover this. They also check that the broker still holds the unfinished QoS 2 exchange after the reconnect, and that a new QoS 2 publish reusing its packet identifier replaces it and is delivered.

## [mqtt5 0.46.0] - 2026-10-02

### Changed

- **The client's offline queue is now bounded** (part of #168). QoS 1 and 2 publishes made while disconnected were limited only by the packet identifier space (65,535 messages), each holding its full payload, so memory was effectively unbounded. The queue now enforces `ConnectOptions::session_config.max_queued_messages` and `max_queued_size`, which were previously not applied to it. A publish that would exceed either limit fails with `MqttError::OfflineQueueFull` and is not queued; nothing already queued is dropped. Messages put back into the queue on reconnect are never refused, but count toward the limits. The size of a queued message is its encoded PUBLISH packet.
- **New defaults: 1,000 queued messages or 64 MiB.** `max_queued_messages` keeps its default of 1,000. `max_queued_size` goes from 1 MiB to 64 MiB, the same per-client limit the broker uses for its queues. A client that queued more than this while offline will now get `OfflineQueueFull` instead.
- Requires mqtt5-protocol 0.16.

## [mqtt5-protocol 0.16.0] - 2026-10-02

### Breaking

- **`MqttError` is now `#[non_exhaustive]`.** Code that matches on it exhaustively needs a wildcard arm. Future error variants are then no longer a breaking change.

### Added

- `MqttError::OfflineQueueFull { max_messages, max_bytes }`, returned when a publish would exceed the client's offline queue limits.

## [mqttv5-cli 0.29.5] - 2026-10-02

### Changed

- Requires mqtt5 0.46.

## [mqtt5-wasm 2.1.4] - 2026-10-02

### Changed

- Requires mqtt5 0.46 and mqtt5-protocol 0.16. No change to the wasm API.

## [mqtt5 0.45.3] - 2026-10-02

### Fixed

- **Publishes queued while offline now go through the codec and carry the trace context** (part of #168). A QoS 1 or 2 publish made while the client was disconnected was queued before the codec registry encoded its payload and before the OpenTelemetry trace context was injected, so after reconnecting it went out uncompressed, without its content type, and without `traceparent`. Queued and live publishes are now built the same way, and the trace context is the one active when `publish()` was called.

## [mqtt5 0.45.2] - 2026-10-02

### Fixed

- **A cancelled `publish()` no longer keeps a Receive Maximum slot** (part of #168). A QoS 1 or 2 publish takes a send-quota slot before its message is stored as in flight. If the `publish()` future was dropped in between, for example by a timeout or a `select!` while it waited on a lock, the slot was never returned, and with a small Receive Maximum every later QoS 1 or 2 publish waited until the next reconnect. The slot is now returned when the future is dropped before the message is stored.

## [mqtt5 0.45.1] - 2026-10-01

### Fixed

- **`max_queued_bytes_per_client` now limits the memory a queue actually uses** (#160). A queued message was counted by its payload length alone, so its topic, client id, user properties, content type, response topic, correlation data and the queue entry itself went uncounted, and a queue of small messages could occupy well over its configured byte limit. Each entry is now counted by `QueuedMessage::footprint` plus the queue's per-entry overhead, both when pushed and when reloaded from disk at startup. Queues of small messages now reach the byte limit, and start dropping their oldest entries, sooner than before.

### Added

- `QueuedMessage::footprint`.

## [mqtt5 0.45.0] - 2026-10-01

### Breaking

- **`broker::storage::QueueOp` and `broker::storage::QueueWriter` are no longer public.** They described the file backend's internal write-behind channel, which is gone.

### Fixed

- **The file backend's memory no longer grows with QoS 1/2 throughput** (#158, #159). Every outbound QoS 1/2 delivery stores an inflight row and removes it on acknowledgement, and every queued message is written and later deleted; these went through an unbounded channel to a single writer task, which fell behind under load. A 30-second QoS 1 flood (16 publishers, 8 subscribers, 256-byte payloads) left about 11 million operations in the channel and the broker at 4.6 GB, against 54 MB on the memory backend. Writes and removals now update a shared pending map in place, so a row removed before it reaches the disk cancels its write immediately, and the writer flushes that map every 250 ms or once it holds 8192 rows. Pending state is bounded by the rows that are actually open, so the same flood now holds the broker at 55 MB.

## [mqttv5-cli 0.29.4] - 2026-10-01

### Changed

- Requires mqtt5 0.45.

## [mqtt5-wasm 2.1.3] - 2026-10-01

### Changed

- Requires mqtt5 0.45. No change to the wasm API.

## [mqtt5 0.44.2] - 2026-10-01

### Fixed

- **Connecting no longer blocks a runtime thread while the broker's hostname is resolved** (#156). `MqttClient::connect` and its variants resolved the address with the blocking `ToSocketAddrs`, so a slow DNS server stalled the tokio worker thread running the connect, and every task scheduled on it. Resolution now uses `tokio::net::lookup_host`. The bridge's TLS connection path had the same blocking lookup and now uses it too.

## [mqttv5-cli 0.29.3] - 2026-10-01

### Fixed

- `mqttv5 bench` resolves the broker address without blocking the runtime.

## [mqtt5 0.44.1] - 2026-09-30

### Fixed

- **A resumed session no longer receives a new message before the older unacknowledged one it is resuming.** After a broker restart, a publish routed to a reconnecting client between its registration and the reload of its persisted inflight messages went straight to delivery, while the older inflight message was put back on the queue behind it ([MQTT-4.4.0-1], #151). A connection is now treated as behind until its session has bound, so such a publish is queued after the reloaded message.

### Added

- `MessageRouter::register_unbound_session`, and `ClientQueue::awaiting_bind`, `ClientQueue::expect_bind` and `ClientQueue::mark_bound`.

## [mqtt5 0.44.0] - 2026-09-29

### Breaking

- **`broker::router::Registration` has a new public field, `epoch`**: the session queue's epoch at the moment the connection registered. Code that builds `Registration` with a struct literal must set it.

### Fixed

- **A client that reconnects with a clean start and subscribes before the previous connection has finished handing off now receives its retained messages.** The new connection's packets are handled during the hand-off, so its QoS 1 and 2 retained messages, and publishes routed to its new subscriptions, were queued and then discarded when the session bound. The hand-off can last up to 30 seconds when the previous connection's socket is blocked. A clean start now discards the previous session's queue when the connection registers instead of when it binds.
- **A connection displaced by a clean-start takeover can no longer re-queue its undelivered messages into the new session.** Its re-queues and retained-message pushes are now dropped once the new session has discarded the queue. This also covers a hand-off that timed out while the previous connection was still running.

### Added

- `ClientQueue::requeue_front_in_epoch`.

## [mqttv5-cli 0.29.2] - 2026-09-29

### Changed

- Requires mqtt5 0.44.

## [mqtt5-wasm 2.1.2] - 2026-09-29

### Changed

- Requires mqtt5 0.44. A connection displaced by a clean-start takeover no longer re-queues undelivered messages into the new session. No change to the wasm API.

## [mqtt5 0.43.1] - 2026-09-27

### Fixed

- **A clean-start reconnect no longer receives a message routed to the session it replaced.** A publish routed to a client just before that client reconnected with `clean_start=1` could land in the new session's queue after the queue had been cleared, delivering a message for a subscription the new session never made (#150). Each client queue now counts its full clears, and a message routed before the latest one is dropped. A resumed session still receives it.
- **The file backend no longer writes a queued message to disk after it was delivered or cleared.** A message delivered or cleared at the same moment it was queued could have its delete reach the storage writer before its write, leaving the file on disk; after a restart it was loaded again and redelivered. Writes are now handed to the storage writer before the entry becomes visible to delivery or clearing.

### Added

- `ClientQueue::epoch` and `ClientQueue::push_in_epoch`.

## [mqtt5 0.43.0] - 2026-09-27

### Breaking

- **`broker::config::QuicConfig` and `broker::quic_acceptor::QuicAcceptorConfig` have three new public fields**: `max_concurrent_streams`, `stream_receive_window` and `disable_segmentation_offload`. Code that builds either struct with a struct literal must set them; `QuicConfig::new` and `QuicAcceptorConfig::new` set them to their defaults.

### Added

- **Broker QUIC flow-control settings.** `max_concurrent_streams` caps the unidirectional and bidirectional streams a client may open at once (QUIC default 100); `stream_receive_window` sets the per-stream receive window (default 262144 bytes); `disable_segmentation_offload` turns off UDP segmentation offload, so each datagram is sent separately. Set them with `with_max_concurrent_streams`, `with_stream_receive_window` and `with_disable_segmentation_offload`.
- **Per-connection QUIC statistics.** When `MQTT5_QUIC_STATS_DIR` names a directory, the broker writes one CSV per QUIC connection, with a row every 100 ms and a last row at close: RTT, congestion window, lost packets, congestion events and sent packets on the broker's path, and the STREAM_DATA_BLOCKED, DATA_BLOCKED and STREAMS_BLOCKED (uni) frames received from the client. Unset, nothing is sampled.

### Fixed

- **The client's QUIC stream limit is now applied.** `QuicConfig::with_max_concurrent_streams` (and `MqttClient::set_quic_max_streams`, and the bridge's `quic_max_streams`) was stored but never passed to the QUIC transport, so the broker could open up to the QUIC default of 100 streams toward the client. It now caps the streams the broker may open.
- **Eight QUIC multistream integration tests no longer pass without checking anything when a client fails to connect.** They returned early, so with missing test certificates they reported success.

## [mqttv5-cli 0.29.1] - 2026-09-27

### Added

- `mqttv5 broker` flags `--quic-max-streams <N>`, `--quic-stream-window <BYTES>` and `--quic-disable-offload` (environment variables `MQTT5_QUIC_MAX_STREAMS`, `MQTT5_QUIC_STREAM_WINDOW`, `MQTT5_QUIC_DISABLE_OFFLOAD`), backed by the mqtt5 0.43.0 broker settings.
- Requires mqtt5 0.43.

## [mqtt5-wasm 2.1.1] - 2026-09-27

### Changed

- Requires mqtt5 0.43. No change to the wasm API.

## [mqtt5 0.42.0] - 2026-09-25

### Breaking

- **An absent Session Expiry Interval in an MQTT v5 CONNECT now means 0**, as §3.1.2.11.2 requires: the session ends when the network connection closes. Before, the broker kept such sessions, with their subscriptions and queued messages, forever. Clients that resume with Clean Start 0 must set a non-zero Session Expiry Interval (`ConnectOptions::with_session_expiry_interval`). For MQTT v3.1.1, CleanSession=0 keeps the session and CleanSession=1 now ends it at disconnect. Reported in #171.
- **`BrokerConfig::session_expiry_interval` is now the maximum Session Expiry the broker grants.** A client that asks for more, or an MQTT v3.1.1 CleanSession=0 session, gets the maximum. MQTT v5 clients are told the granted value in the CONNACK Session Expiry Interval (§3.2.2.3.2); an MQTT v3.1.1 CONNACK carries no properties. A Session Expiry sent on DISCONNECT is capped the same way. The setting was previously unused. Its default is `u32::MAX` seconds (no limit), so nothing is capped unless you set it.
- **With persistence disabled, every connection now has an in-memory session that ends at disconnect.** Will Messages are now published; before, no Will was ever sent without persistence. Because the session ends at disconnect:
  - a delayed Will is published at disconnect;
  - CONNACK returns Session Expiry Interval 0 when the client asked for more;
  - Session Present is always 0;
  - a connection that takes over a ClientID never inherits the previous connection's subscriptions.
- **Session ownership is now one protocol**, verified with TLA+ in `specs/tla/session-ownership/`.
  - **The session slot.** Each ClientID has one. Claiming a session (before CONNACK), applying a SUBSCRIBE, UNSUBSCRIBE or QUIC flow close, releasing a session, and sweeping it each run as one critical section over the router and storage.
  - **What the claim does.** It decides Session Present, writes the session, and sets the router's subscriptions for the ClientID to exactly the session's. A displaced connection changes nothing.
  - **What this fixes:**
    - a SUBSCRIBE racing a takeover left a session that never expired;
    - a failed or aborted handshake overwrote or orphaned a live connection's session;
    - a resumed session kept routing a subscription that is no longer authorized (#173);
    - a takeover or clean start inherited subscriptions;
    - a new connection could claim a session while it was still being released;
    - the sweep could delete a session a new connection had just claimed.
- **The file storage backend group-commits session writes.** Sessions live in one append-only log, `sessions/sessions.log`.
  - A write is visible to later readers at once.
  - One flush appends and fsyncs every pending write.
  - CONNACK, SUBACK/UNSUBACK and the end of DISCONNECT processing wait for the flush that covers their write and every earlier one, so a crash can no longer lose an acknowledged session or bring back a discarded one.
  - A failed flush rejects all pending writes and restores the last durable state.
  - The log is compacted when it is larger than both 1 MB and twice its live size.
  - A SUBSCRIBE or UNSUBSCRIBE is stored in one write however many filters it carries, so it waits for one flush.
  - 1000 concurrent CONNECTs are acknowledged in about 70 ms, where a per-write fsync under a global lock needed about 9 s.
  - The ordering rule (no acknowledgement before the flush covering the write and every earlier one) is model-checked in `specs/tla/session-ownership/`. The failure path (rejecting pending writes, restoring the durable state, repairing the log) is not in the model; it is covered by tests.
- **The session log is robust against damage and failed writes.**
  - Every record carries a CRC-32 and an explicit type (put or remove), so a damaged record is detected instead of being misread, and a damaged update can no longer be replayed as a removal.
  - A damaged record is skipped and replay continues with the records after it. Before, replay stopped at the first damaged record and startup compaction deleted every later session. When anything other than an incomplete last line is discarded, the original log is kept as `sessions/sessions.log.corrupt-<unix millis>` and the broker logs an error.
  - A write whose flush failed is truncated out of the log before the failure is reported, so a restart cannot bring back a write the client was told had failed. If the truncation fails, the log is rewritten; until that succeeds, every session write fails.
  - If the log cannot be rewritten at startup (full disk, read-only directory), the broker starts with the replayed sessions and refuses session writes until a rewrite succeeds, instead of refusing to start.
  - Leftover temporary files from an interrupted write are removed at startup. A legacy session file that cannot be read or parsed during migration is kept as `<name>.corrupt-<unix millis>`, and an unreadable log is moved to `sessions.log.unreadable-<unix millis>`; neither overwrites an earlier copy.
  - The `.storage_version` file is replaced atomically (temp file, fsync, rename, directory fsync).
- **Storage format version 2.** Version 1 directories are migrated on open; older brokers refuse a version 2 directory. **Back up the storage directory before upgrading.** Rolling back means restoring that backup, because older builds refuse version 2. A broker that finds a storage version newer than it supports refuses to start and says to run the version that wrote the directory or restore the backup; it no longer suggests a `mqttv5 storage backup` command, which does not exist. On Windows, the compaction rename relies on NTFS metadata journaling. `FileBackend::flush_sessions`, `FileBackend::start_flush_task`, `DynamicStorage::flush_sessions` and the 5 s flush task are removed. `MessageRouter::recover_sessions` takes the maximum Session Expiry.
- **Sessions survive a broker restart as the protocol requires.** Reported in #172.
  - The disconnect time is persisted (`ClientSession::disconnected_at`), so an ended session expires at its disconnect time plus its expiry.
  - A session that was connected when the broker stopped is treated as disconnected at boot.
  - Expiry-0 sessions are dropped at startup.
  - The router's subscriptions are rebuilt from the persisted sessions, so an offline persistent session receives and queues messages before its client reconnects.
  - Session files from earlier versions still load.
- **`ClientSession` has new public fields.** Code that builds it with a struct literal must add them:
  - `connection_token`, which now holds the router generation of the owning connection;
  - `connected`;
  - `disconnected_at`.
  Router generations are now epoch-qualified, so they don't repeat across restarts.
- **Expired sessions are removed only by the sweep.** `StorageBackend::get_session` and `StorageBackend::cleanup_expired` no longer remove them; `MessageRouter::sweep_sessions` does, and it replaces `MessageRouter::cleanup_stale_subscriptions`.
- `MessageRouter::release_client` reports a missing registration as `Release::Displaced`. `MessageRouter::arm_will` and `MessageRouter::clear_stored_will` identify the connection by its generation.

### Fixed

- **A delayed Will Message is cancelled when a new connection for the same ClientID opens before the Will Delay Interval elapses** (`[MQTT-3.1.3-9]`, `[MQTT-3.1.2-8]`). This holds whether the new connection resumes the session, starts clean, or takes over a live connection. Before, the broker always published the Will after the delay. The pending Will is cancelled when the new session is claimed, before CONNACK. Reported in #154.
- **The Will is published when the Will Delay Interval elapses or the session ends, whichever comes first.** A Session Expiry Interval of 0 publishes it at disconnect.
- **Session Expiry is counted from disconnect**, as §3.1.2.11.2 requires. A connected client's session never expires.
- **A resumed session takes its Session Expiry Interval from the resuming CONNECT** instead of keeping the value from the connection that created it. A live expiry-0 session that is taken over is never resumed.
- **A Session Expiry Interval sent on DISCONNECT is applied** (§3.14.2.2.2). A non-zero value after a CONNECT value of 0 is a Protocol Error: the broker sends DISCONNECT 0x82, closes the connection, publishes the Will, and ends the session. Reported in #171.
- **The CONNACK sent after enhanced authentication carries the same properties as a plain CONNACK**, including a capped Session Expiry Interval. Enhanced authentication now completes before the connection starts its normal packet loop.
- **A published Will, or one deleted by DISCONNECT 0x00, is removed from the stored session state** (`[MQTT-3.1.2-10]`).
- **The connect timeout no longer cancels a claim in progress.** Before, it could leave a router owner with no connection and a session stuck connected.
- **A claim whose write fails gets CONNACK 0x88** and no longer disconnects the live owner. A SUBSCRIBE or UNSUBSCRIBE whose write fails is not acknowledged, and its route change is undone; the broker sends DISCONNECT 0x80 and closes the connection, and the Will is published. A session left connected by a failed release write is ended by the sweep.
- **The DISCONNECT Session Expiry is stored when the DISCONNECT is processed.**
- **Multi-step enhanced authentication applies the Will QoS/Retain checks and the client Receive Maximum**, like a plain CONNECT.
- **A failed multi-step enhanced authentication is refused with CONNACK** carrying the provider's reason code (0x87 Not authorized), or with DISCONNECT during re-authentication. Before, the broker sent an AUTH packet with that reason code, which AUTH may not carry (`[MQTT-3.15.2-1]`).
- **The server's final Authentication Data reaches the client.** It is sent in the CONNACK after enhanced authentication, and in the AUTH 0x00 that ends a re-authentication. Before, it was dropped, so a SCRAM client never received the server signature.
- **Startup recovery is concurrent and caps stored expiry to the configured maximum.** Before, 500 sessions left connected by a crash delayed the first CONNACK by over 5 s. Measured on a Mac release build, the first CONNACK now comes about 44 ms after start with 500 such sessions, and about 0.5 s with 5000. An unreadable session log or legacy session file no longer blocks startup or a ClientID.
- **The connected-clients statistic no longer underflows when a handshake fails.** In debug builds, the underflow made a later handler panic. Reported in #175.
- The conformance test for `[MQTT-3.1.3-9]` passed vacuously. It now waits past the delay, with a positive control. New conformance tests cover an absent Session Expiry and a Session Expiry sent on DISCONNECT.

### Added

- `broker::session_slot` (`SessionSlots`, `SessionSlotGuard`), `MessageRouter::lock_session`, `MessageRouter::set_client_subscriptions`, `MessageRouter::sweep_sessions`, `MessageRouter::recover_sessions`, `MessageRouter::is_current_owner`, `MessageRouter::stored_subscription_request`, `MessageRouter::claim_will`, `MessageRouter::cancel_pending_will`, `MessageRouter::allocate_generation`, `MessageRouter::register_session_as` and `MqttBroker::storage`.
- `StorageBackend::update_session`, `StorageBackend::remove_owned_session`, `StorageBackend::remove_expired_session` and `StorageBackend::session_client_ids`, with default implementations. The first three are atomic in the memory and file backends.
- `ClientSession::expiry_from_connect`, `ClientSession::granted_expiry`, `ClientSession::will_publish_delay`, `ClientSession::mark_connected`, `ClientSession::mark_disconnected` and `broker::storage::unix_millis_now`.

## [mqttv5-cli 0.29.0] - 2026-09-25

### Breaking

- **The broker's file storage is migrated to version 2 on first start**, and the migration is one-way: sessions move into `sessions/sessions.log`, and earlier mqttv5 versions refuse a migrated directory. **Back up the storage directory (`--storage-dir`, default `./mqtt_storage`) before upgrading.** Rolling back means stopping the broker and restoring that backup. Version 1 directories are migrated automatically.
- **`broker --session-expiry` is now an optional maximum Session Expiry the broker grants** (default: no limit). Before, it defaulted to 3600 and had no effect. `broker generate-config` no longer writes a `session_expiry_interval`; add one to set a maximum.
- **The broker ends a session at disconnect when an MQTT v5 client sends no Session Expiry Interval**, as mqtt5 0.42.0 does. Clients that resume with Clean Start 0 must send a non-zero Session Expiry Interval.

### Changed

- `--no-clean-start` without `--session-expiry` now sends a Session Expiry Interval of 1 hour, so the resumed session also survives this run. An explicit `--session-expiry`, including 0, still takes precedence.
- Requires mqtt5 0.42.

## [mqtt5-wasm 2.1.0] - 2026-09-25

### Changed

- **An absent Session Expiry Interval in an MQTT v5 CONNECT now means 0 in the in-browser broker**: the session ends when the connection closes. Clients that resume with Clean Start 0 must set `sessionExpiryInterval`.
- **`BrokerConfig.sessionExpiryIntervalSecs` is now the maximum Session Expiry the broker grants.** It applies to CONNECT and DISCONNECT values and to MQTT v3.1.1 persistent sessions. It is returned in CONNACK only when it caps an MQTT v5 client's value. Its default is 4294967295 (no limit). Before, the broker put 3600 in every CONNACK without applying it.
- **The in-browser broker uses the same session ownership protocol as mqtt5 0.42.0.** A clean start, or a takeover of a live expiry-0 session, never resumes or inherits the previous session's subscriptions (#174). SUBSCRIBE and UNSUBSCRIBE from a displaced connection change nothing. Expired sessions are swept periodically.
- Requires mqtt5 0.42.

### Added

- `BrokerConfig.sessionSweepIntervalSecs` (default 3600 s).

### Fixed

- **The in-browser broker cancels a delayed Will when the client reconnects within the Will Delay Interval**, and publishes it no later than session end. This is the same fix as mqtt5 0.42.0.
- **Session Expiry is counted from disconnect.** A resumed session takes the resuming CONNECT's Session Expiry, and a Session Expiry sent on DISCONNECT is applied, as in mqtt5 0.42.0. A non-zero value after 0 is answered with DISCONNECT 0x82.
- **Will Delay Intervals longer than about 24.8 days no longer fire immediately or throw.** The timer now sleeps in chunks.
- **The in-browser broker detects a client closing its MessagePort** (the port's `close` event) and treats it as an abnormal disconnect, so the Will is published. Before, a closed port went unnoticed until keep-alive expiry, and never with a keep-alive of 0, which also leaked the connection handler. Environments that don't raise `close` on MessagePort still rely on keep-alive expiry.
- **Enhanced authentication completes before the connection starts serving**, and its CONNACK carries the capped Session Expiry.
- **The claimed session is stored before the connection is registered**, so a failed write can't disconnect the live owner; the client gets CONNACK Server Unavailable. Failing to discard queued or inflight messages on Clean Start is only logged.
- **A published Will, or one deleted by DISCONNECT 0x00, is removed from the stored session** (`[MQTT-3.1.2-10]`).

## [mqtt5 0.41.0] - 2026-09-23

A client-side conformance audit drove the real `MqttClient` against a raw-byte fake broker for each of the 149 normative statements in MQTT v5.0 that apply to a client. About 40 MUST statements failed. All are fixed here, and each is pinned by a test named after its OASIS statement ID in `crates/mqtt5/tests/conf_client_{a,b,c,d}.rs`.

### Breaking

- **A fresh client that receives Session Present=1 now closes the connection** with DISCONNECT 0x82 and `connect` returns an error, as `[MQTT-3.2.2-4]` requires. A client instance counts as holding session state once it has connected before. To resume a broker-held session from a freshly started process on purpose (the deferred-ack crash-recovery pattern), set the new `ConnectOptions::resume_existing_session` / `with_resume_existing_session(true)`. Session Present=1 in answer to Clean Start=1 is always rejected.
- **`ConnectOptions` has a new public field, `resume_existing_session`.** Code that builds `ConnectOptions` with a struct literal must add it.
- **Invalid outbound requests are now rejected before anything is sent.** This covers topic names with wildcards, empty topics without a Topic Alias, malformed topic filters and `$share` filters, wildcard Response Topics, Subscription Identifiers on PUBLISH or 0 on SUBSCRIBE, and Topic Alias 0 or above the server maximum. It also covers RETAIN when the server reports Retain Available=0, wildcard, shared or subscription-identifier subscriptions the server reports unavailable, and SUBSCRIBE/UNSUBSCRIBE over the server Maximum Packet Size. Previously all of these were sent and left for the broker to reject.
- **Removed the deprecated session-level retained message store.** It was scheduled for removal in 0.32.0 and nothing in the client or broker used it. The broker's retained messages (`broker::storage::RetainedMessage`, `MessageRouter::get_retained_messages`) are unaffected. Removed:
  - the `mqtt5::session::retained` module
  - `RetainedMessageStore` and `RetainedMessage`, and their `mqtt5::session` re-exports
  - `SessionState::store_retained_message`, `get_retained_messages` and `retained_messages`
  - `test_utils::test_retained_message`
  - `test_utils::TestMessageBuilder::build_retained_batch`
- **Removed the deprecated `WebSocketConfig::with_tls_verification` and `WebSocketConfig::verify_tls`.** Nothing read `verify_tls`. Use `tls_config`.
- **`PublishResult` now reports the real outcome of a publish.**
  - It is `Sent(Delivery)` for an acknowledged publish, or `Queued(PublishHandle)` for a QoS 1/2 publish whose outcome is still open. That covers one queued while offline, and a live publish whose connection ended, whose client disconnected, or whose 10 s acknowledgement wait elapsed before the ack arrived. Such a publish used to return `Err` even though the message stayed in the session and was resent. `publish()` now returns an error only when the message definitely was not delivered. `QoS0` and `QoS1Or2 { packet_id }` are removed.
  - `Delivery` says which QoS was actually used: `Unconfirmed`, `AtLeastOnce { packet_id }` or `ExactlyOnce { packet_id }`.
  - A `PublishHandle` can be awaited. It settles exactly once to a `PublishOutcome`:
    - `Delivered(Delivery)`
    - `Rejected(PublishRejection)`: definitely not delivered
    - `Indeterminate(IndeterminateReason)`: may have been delivered
  - `PublishResult::outcome()` gives the outcome on either path.
  - `mqtt5` no longer re-exports `mqtt5_protocol::PublishResult`.
  - The design is verified in TLA+ in `specs/tla/offline-queue/`.
- **`MessageRouter::subscribe` and `subscribe_as` now take a `SubscriptionRequest`** instead of 10 or 11 separate arguments. Build one with `SubscriptionRequest::new(client_id, topic_filter, qos)` and the `with_*` setters. The defaults match the values callers passed before.
- **The broker rejects packets with non-zero reserved fixed-header flags on every packet type** (`[MQTT-2.1.3-1]`). This covers CONNECT, PINGREQ, DISCONNECT and AUTH, which were previously accepted; SUBSCRIBE, UNSUBSCRIBE, PUBREL and the acks were already checked. The check comes from `mqtt5-protocol` 0.15.2, so an `mqtt5` 0.40 broker picks it up through `cargo update`.
- **With deferred ack enabled, an unresolved `AckToken` holds back every later PUBACK/PUBREC on that connection**, including automatic acks for plain subscriptions, because acks must go out in arrival order (`[MQTT-4.6.0-2]`, `[MQTT-4.6.0-3]`). An application that holds a token until some later message arrives can stall itself once the broker's in-flight window fills.

### Fixed

- **Unacknowledged QoS 1/2 PUBLISH and PUBREL are resent when a session resumes** (`[MQTT-4.4.0-1]`), with DUP=1, their original packet identifiers and in their original order (`[MQTT-4.6.0-1]`, `[MQTT-4.6.0-4]`), and within the new connection's Receive Maximum. Before, they were stored and never resent, so QoS 1/2 delivery did not survive a reconnect. QoS 1 entries are now also removed on PUBACK. They used to accumulate forever.
- **Packet identifiers are no longer reused while in flight** (`[MQTT-2.2.1-3]`, `[MQTT-4.3.2-1]`). Allocation skips identifiers held by unacknowledged PUBLISH, outstanding PUBREL and pending SUBSCRIBE/UNSUBSCRIBE.
- **The offline queue goes through the normal publish path.** It used to bypass the send quota, unacknowledged-message tracking, Maximum QoS and Retain Available, and it set DUP=1 on a message's first transmission (`[MQTT-4.3.2-2]`, `[MQTT-3.3.4-7]`, `[MQTT-3.2.2-11]`, `[MQTT-3.2.2-14]`).
- **Send quota is reset on every connection** (`[MQTT-4.9.0-1]`). A publish that timed out waiting for its ack no longer leaks its Receive Maximum slot across reconnects. `disconnect()` is no longer delayed while publishes wait for quota (`[MQTT-3.3.4-8]`).
- **Topic Alias Maximum is enforced and reset on each CONNACK** (`[MQTT-3.2.2-17]`, `[MQTT-3.2.2-18]`). Inbound Topic Aliases are resolved per connection (`[MQTT-3.3.2-10]`). An inbound alias of 0 or above the client maximum is a protocol error. Before, an aliased PUBLISH with an empty topic was acknowledged and then dropped.
- **Protocol errors close the connection properly.** On a malformed packet or protocol violation the client sends DISCONNECT with the matching reason code (0x81, 0x82, 0x93, 0x94, 0x95), flushes it, and closes the network connection. Previously it only marked itself disconnected, kept the socket open, and kept sending PINGREQ. A server DISCONNECT now closes the connection too (`[MQTT-4.13.2-1]`). Nothing is written after the client's own DISCONNECT (`[MQTT-3.14.4-1]`).
- **Inbound checks added:**
  - reserved flags on SUBACK, PUBLISH, SUBSCRIBE and UNSUBSCRIBE (`[MQTT-2.1.3-1]`)
  - the client's advertised Receive Maximum (0x93) and Maximum Packet Size (0x95)
  - Subscription Identifier 0
  - Request Problem Information=0: a Reason String or User Property on a packet other than PUBLISH, CONNACK or DISCONNECT is a protocol error
- **Acknowledgements go out in PUBLISH arrival order when deferred ack is enabled** (`[MQTT-4.6.0-2]`, `[MQTT-4.6.0-3]`). Automatic acks and `AckToken` acks now share one ordered release, so a later ack waits for earlier pending ones. `AckToken::reject` maps reason codes that are invalid for PUBACK/PUBREC to 0x80. Acks still queued when the connection drops are discarded if the new connection reports Session Present=0.
- **WebSocket reads reassemble MQTT packets from the byte stream** (`[MQTT-6.0.0-2]`). Several packets in one frame, or one packet split across frames, used to corrupt payloads or drop the session. A text frame closes the connection (`[MQTT-6.0.0-1]`), and a WebSocket Ping no longer ends the session.
- **QUIC connections close on protocol errors too.** After sending DISCONNECT the client closes the QUIC connection with an application close code and stops its stream readers. Before, it kept accepting server streams and acknowledging messages after its own DISCONNECT. The client's Maximum Packet Size is enforced on QUIC control and data streams (0x95). Topic Aliases are resolved on unidirectional streams. A malformed or oversized packet on a data stream now fails the connection instead of silently dropping that stream. The same goes for a QoS 1/2 PUBLISH on a unidirectional stream, which cannot carry its acknowledgement (DISCONNECT 0x82). Before, it was dropped silently.
- **A publish that waits for send quota across a reconnect is checked again against the new connection** before it is sent: Maximum QoS, Retain Available, Maximum Packet Size and Topic Alias range. Its quota claim is bound to the connection it was taken on, so it can no longer go out uncounted and exceed Receive Maximum (`[MQTT-3.3.4-7]`).
- **Acks released before a Session Present=0 reconnect are dropped** instead of being applied to the new session. Before, a later QoS 2 message reusing that packet identifier could be suppressed as a duplicate.
- **Offline-queued messages are no longer lost silently.**
  - An offline RETAIN publish is rejected immediately if the last CONNACK reported Retain Available=0.
  - At flush, a queued message that no longer fits the new connection (RETAIN not available, larger than Maximum Packet Size) is reported `Rejected` and the flush continues. It used to be dropped with only a log line after `publish()` had returned success.
  - A message above the new Maximum QoS is downgraded, and its outcome reports the QoS actually used.
- **Session resume no longer resends messages the new connection does not allow.** Before resending, each stored PUBLISH is checked against the new Retain Available, Maximum Packet Size and Maximum QoS. One that fails is not sent and is reported `Indeterminate`. A QoS 2 packet identifier abandoned this way is kept out of reuse until the session is lost, so the broker cannot treat a new message as a duplicate. PUBRELs are always resent.
- **Unacknowledged messages are handled explicitly when the session is lost or discarded.** When a Clean Start=0 reconnect gets Session Present=0, unacknowledged QoS 1 messages are sent again first, in order. A QoS 2 message still waiting for PUBREC is reported `Indeterminate`. One that already received PUBREC Success is reported `Delivered`, because the receiver owns it from that point. A Clean Start=1 connect discards unacknowledged session state and reports it (`[MQTT-3.1.2-4]`). Queued messages that were never sent are kept.
- **Races in the offline flush are closed:**
  - A flush or replay task from a replaced connection can no longer write to that connection or store after reconnect.
  - The packet identifiers of queued, in-flush and staged messages cannot be reallocated.
  - Send quota is released when storing a flushed message fails.
- **Connection loss closes the send quota.** Publishes waiting for quota fail immediately with `NotConnected`, instead of waiting out the 30 s backpressure timeout. An interrupted offline flush no longer keeps handles pending after the client is dropped; they resolve `Indeterminate(Abandoned)`.
- **Acknowledgements settle the publish outcome before session state is released**, so a disconnect while an ack is being processed cannot leave a delivered publish unsettled or misreported.
- **A QoS 2 packet identifier abandoned during replay is quarantined before it leaves the session store**, and a queued message downgraded to QoS 0 stays queued if the connection ends before it is written.
- **A replay stuck on a dead, replaced connection can no longer block the next connection's replay and flush or starve its send quota.** A replay task stops writing as soon as its connection ends.
- **Connection loss detected by keepalive fully ends the connection.** It closes the send quota, releases in-flight publish waiters, and stops the packet reader.
- **A PUBACK, PUBREC or PUBCOMP that does not match the QoS stage of its packet identifier is a protocol error** (DISCONNECT 0x82). Before, it released the outbound state. New: `session::state::OutboundStage` and `SessionState::outbound_stage`.
- **PUBACK, PUBREC and PUBCOMP received on a QUIC server-opened data stream settle the publish outcome and are stage-checked** exactly as on the control stream.
- **A PUBREC with an error reason code reports the publish as rejected only after its stored state has been removed.** If processing is interrupted before that, the publish stays pending and is resent on session resume. An error-code PUBREC for a packet identifier already at the PUBREL stage is a protocol error (DISCONNECT 0x82).
- **The broker bridge counts a publish as sent only once it is acknowledged.**
- **Packet identifier allocation no longer scans the offline queue.** With tens of thousands of queued messages, each `publish` used to spend over a second of CPU without yielding.
- **On MQTT 3.1.1 connections, v5-only publish properties are ignored instead of rejected.** They were never encoded anyway. This covers Topic Alias, Response Topic and Subscription Identifier. Topic names are still validated.
- **CONNECT carries `request_problem_information`, `request_response_information` and user properties**, which were silently dropped. The client never sends AUTH when CONNECT had no Authentication Method (`[MQTT-4.12.0-7]`). The Assigned Client Identifier is adopted for later reconnects (`[MQTT-3.1.3-2]`).

## [mqttv5-cli 0.28.8] - 2026-09-23

### Changed

- Depends on `mqtt5` 0.41. `pub` and `sub` with `--no-clean-start` set `resume_existing_session`, so they resume the broker-held session as before.
- `pub` and `bench` report an error when a QoS 1/2 publish is not acknowledged, instead of printing success.

## [mqtt5-wasm 2.0.0] - 2026-09-23

### Breaking

- **The Rust option methods are now snake_case.** On `WasmConnectOptions`, `WasmReconnectOptions`, `WasmPublishOptions`, `WasmSubscribeOptions`, `WasmWillMessage` and `MessageProperties`, `set_keepAlive` is now `set_keep_alive`, `cleanStart` is now `clean_start`, and so on. Rust code that calls these methods must be updated. **The JavaScript/TypeScript API is unchanged**: every property and method keeps its camelCase JS name. Only the raw wasm export symbols in the generated `InitOutput` interface are renamed (for example `connectoptions_cleanStart` is now `connectoptions_clean_start`). That affects only code that calls the raw exports directly.
- **A freshly created client now rejects Session Present=1** with DISCONNECT 0x82, and `connect` fails, as `[MQTT-3.2.2-4]` requires. Set `resumeExistingSession` to resume a broker-held session from a new client instance on purpose. A client instance that has connected before, including one that auto-reconnects, resumes normally.
- **Invalid requests are rejected before anything is sent**, and QoS 1/2 publishes wait while the server's Receive Maximum is exhausted.
- **A publish above the server's Maximum QoS is downgraded and the QoS used is reported.** `publishWithOptions` now resolves with the QoS used (`Promise<number>`, previously `Promise<void>`), and `publishQos1`/`publishQos2` callbacks receive it as a second argument. At Maximum QoS 0 they resolve with packet id 0 and call the callback with `(0, 0)`.
- **Pending publishes settle with an `indeterminate: ...` error, not reason code 128, when their outcome is unknown.** This happens when the session is discarded by Clean Start, lost (Session Present=0), ends with the connection, or holds a message that no longer fits the new connection's limits. The message says the publish may have been delivered.

### Added

- **`ConnectOptions.resumeExistingSession`.** It lets a freshly created client accept Session Present=1 from a broker-held session. The `session-recovery` and `qos2-recovery` examples use it.

### Fixed

- **The browser client now follows the same client-side conformance rules as the native client.** This release fixes the missing PUBACK for inbound QoS 1 messages, byte loss when several packets arrived in one frame, packet identifier reuse, and the missing resend on session resume. It also adds topic and filter validation, and enforcement of the server's Receive Maximum, Topic Alias Maximum, Maximum QoS, Retain Available and Maximum Packet Size. Protocol errors now send DISCONNECT with a reason code and close the transport. With `keepAlive=0`, the client no longer sends PINGREQs. Tests: `crates/mqtt5-wasm/tests/conformance_client.rs`, now run in CI under Node.
- **Session lifetime follows the protocol.** With MQTT 3.1.1 and `cleanStart=false`, the session now survives connection loss. Before, it was discarded, and the reconnect was then rejected forever. With MQTT v5, the Session Expiry Interval from the server's CONNACK takes precedence over the requested one. Automatic reconnects send Clean Start=0 only while the client still holds session state (or `resumeExistingSession` is set), and Clean Start=1 otherwise. The native client instead always reconnects with the configured Clean Start.
- **`disconnect()` settles pending publish promises and QoS callbacks** with a "message remains in session" error when the session outlives the connection. Before, they could hang forever. A later `connect` on the same instance resumes the session and resends.
- **Resent PUBRELs are counted against a lowered Receive Maximum** after a resume (`[MQTT-3.3.4-7]`).
- **Session resume re-checks each unacknowledged PUBLISH against the new CONNACK** (Retain Available, Maximum Packet Size, Maximum QoS). A message that no longer fits is not resent, and its promise or callback settles as indeterminate. A QoS 2 packet identifier abandoned this way is not reused until the session is discarded, so the broker cannot mistake a new message for a duplicate. PUBRELs are still resent.
- **When a Clean Start=0 reconnect gets Session Present=0**, unacknowledged QoS 1 publishes are sent again as new messages (DUP=0, original order) and resolve on acknowledgement. Unacknowledged QoS 2 publishes settle as indeterminate. A connect with Clean Start=1 discards the client's session state before CONNECT (`[MQTT-3.1.2-4]`).
- **A publish waiting for send quota fails instead of going out on a different connection** if the connection changed while it waited.
- **Publishes on MQTT 3.1.1 connections are encoded as 3.1.1.** They used to be encoded as v5, which corrupted the payload. v5-only properties are ignored on 3.1.1.
- **The in-browser broker no longer panics on the first routed PUBLISH.** Before, `tokio::time::Instant` was called on wasm32.

### Changed

- Depends on `mqtt5` 0.41 and `mqtt5-protocol` 0.15.2.

## [mqtt5-protocol 0.15.2] - 2026-09-23

### Added

- **`PacketIdGenerator::next_available(in_use)`** returns the next identifier that isn't in use, or `None` when all are taken.
- **`validation::is_valid_subscription_filter` / `validate_subscription_filter`** validate topic filters, including the `$share/{ShareName}/{filter}` rules (`[MQTT-4.8.2-1]`, `[MQTT-4.8.2-2]`).

### Fixed

- Packet decoding now checks fixed-header reserved flags for every packet type (`[MQTT-2.1.3-1]`).
- `TopicAliasManager` no longer overflows when the alias maximum is 65535.

## [mqtt5 0.40.0] - 2026-09-08

### Breaking

- **`MessageRouter::register_client` now takes a `DeliveryLanes` (two per-client lane senders) and a `QueueHandle` instead of a single delivery-channel sender, and new public types back the per-client delivery queue** (`ClientQueue`, `QueueHandle`, `QueueLimits`, `QueueRegistry`, `DeliveryLanes`, `Registration`, `Release`, and related). Code that drives the router directly — a custom broker front-end, as `mqtt5-wasm` does — must build the two lanes and obtain the client's queue handle; in-process broker use through `MqttBroker` is unaffected.

### Fixed

- **A saturating QoS 1 flood to a slow but still-connected subscriber no longer stalls delivery or grows broker memory without bound.** When a subscriber's bounded delivery channel filled, QoS >= 1 messages were diverted into the offline queue — the structure meant for *disconnected* clients — which was unbounded and never drained while the client stayed connected, so delivery to that subscriber stalled and broker RSS grew from ~9 MB to ~15 GB in a single run. The offline and live paths are now one ordered, bounded, back-pressured path: a per-client `ClientQueue` (bounded, drop-oldest) drained in bounded batches; two delivery lanes with a real Receive-Maximum window; the PUBACK/PUBREC withheld until the message is placed; and session takeover, clean-start discard, and bridge ingress reworked to keep it correct under the new model. The in-browser `mqtt5-wasm` broker moves to the same path. Reported in issue #148; two narrow residual edge cases are tracked as #150 and #151.

## [mqttv5-cli 0.28.7] - 2026-09-08

### Changed

- Depends on `mqtt5` 0.40.

## [mqtt5-wasm 1.4.6] - 2026-09-08

### Changed

- Depends on `mqtt5` 0.40 and `mqtt5-protocol` 0.15.1. The wasm broker's delivery path moves to the same bounded per-client delivery queue as the native broker (see mqtt5 0.40.0).

## [mqtt5-protocol 0.15.1] - 2026-09-08

### Added

- **`Properties::subscription_identifiers()` and `Properties::remove_subscription_identifiers()`** — read every Subscription Identifier on a packet, or strip them all. Used by the broker's bridge ingress to deliver each overlapping topic mapping exactly once.

## [mqtt5 0.39.3] - 2026-09-08

### Fixed

- **Concurrent publishes to the same topic no longer race to open duplicate per-topic QUIC streams.** Under the per-topic delivery strategy the broker caches one server-initiated QUIC stream per topic in `topic_streams`. To send, `send_on_topic_stream` **removed** the stream's `StreamInfo` (owning the `SendStream`) from the map, wrote to it, then re-inserted it. Two publishes to the same topic that overlapped in that window found the entry absent and each opened a fresh stream, so a hot topic accumulated redundant streams, evicted other topics' cached streams under `max_cached_streams`, and reported an inflated per-topic stream count. The cache now holds each stream as an `Arc<StreamInfo>` whose `SendStream` sits behind its own `Mutex` (and `last_used` behind a `std::sync::Mutex`); `get_or_create_topic_stream` keeps the entry in the map and returns a shared handle, and a send locks only that stream's mutex. Concurrent sends to one topic now share the single cached stream, serialized by its mutex, instead of racing to create duplicates. Landed in #152, which lacked a changelog note for this broker change.

## [mqtt5 0.39.2] - 2026-09-07

### Fixed

- **The broker now sends `DISCONNECT` with reason code 0x8E (Session taken over) to the displaced client on session takeover**, as `[MQTT-3.1.4-3]` requires, before closing its connection. Previously it only closed the socket, so the superseded client saw a plain network drop and could not tell a takeover from any other loss. A client that reports disconnect reasons (mqtt5 0.39.0 and later) now receives `DisconnectReason::ServerDisconnect(SessionTakenOver)` and can decide not to reconnect into a takeover flap. The conformance test for `[MQTT-3.1.4-3]` previously accepted a bare close; it now requires the `DISCONNECT`. Reported in issue #147.

## [mqtt5 0.39.1] - 2026-09-06

### Fixed

- **A panicking subscription callback no longer stops message delivery for the whole client.** Every delivered message ran through a single lazily-spawned worker task that invoked the user callback with no panic isolation. A callback panic unwound the worker, the `OnceLock` kept handing out the dead channel's sender, and `dispatch` discarded the send error, so from then on every message routed through that manager was silently dropped while the connection stayed up and `is_connected()` kept returning `true`. It survived reconnects, since the manager is built once per client. The `subscribe_with_ack` worker had the same defect. Both workers now run each callback under `catch_unwind`, log the panic at `error` level with the topic, and keep going, so one panicking callback loses one message instead of the client. If a worker is ever gone, `CallbackManager::dispatch` now logs and returns an error rather than dropping the message silently, and the ack worker logs the drop. Connection event callbacks run under the same isolation. Reported in issue #124.

## [mqtt5 0.39.0] - 2026-09-05

### Breaking

- **`ConnectionEvent`, `DisconnectReason`, and `ReasonCode` are now `#[non_exhaustive]`.** New reason codes and event variants stay additive from here on, so a `match` on any of these enums outside the crate needs a wildcard arm. `DisconnectReason::ServerClosed`, which nothing ever produced, is removed; a broker-initiated disconnect is now reported as `DisconnectReason::ServerDisconnect(ReasonCode)` carrying the broker's reason code.
- **`MqttClient::on_error` and `MqttClient::clear_error_callbacks` are removed, along with the `ErrorCallback` type.** The registered callbacks were never invoked: the only place they could have been hooked is the reader error path, which now feeds `ConnectionEvent::Disconnected` with a reason, so wiring them would have reported the same failure twice. Use `on_connection_event` instead. Reported in issue #125.

### Fixed

- **The client now reports that a connection was lost, and why.** `ConnectionEvent::Disconnected` previously fired only for an application-initiated `disconnect()` and one custom-TLS connect-failure path; a dropped TCP connection, a broker `DISCONNECT`, or a keepalive timeout only flipped an internal flag, so a subscriber saw `Connected`, later another `Connected`, and never learned anything was lost in between. The packet reader now emits `Disconnected` when it terminates, with the reason derived from the cause: `ServerDisconnect(reason_code)` for a broker `DISCONNECT`, whose reason code was previously logged and discarded; `NetworkError` for a transport drop; `AuthFailure` for a failed re-authentication; `ProtocolError` otherwise. The keepalive task emits `Disconnected { KeepAliveTimeout }` on a missed `PINGRESP` and `NetworkError` when a `PINGREQ` cannot be written. Each connection emits at most one `Disconnected`: the transition is a compare-and-swap on the connection flag guarded by the connection epoch, so a client-initiated `disconnect()` reports only `ClientInitiated` and a stale task from a previous connection reports nothing. Reported in issue #123.
- **`ConnectionEvent::Connecting` and `ConnectionEvent::ReconnectFailed` now fire.** Both were declared, documented, and matched in the examples, but the client never produced them. `Connecting` fires on the initial `connect` / `connect_with_options` (plain and TLS), `Reconnecting { attempt }` on each automatic retry, and `ReconnectFailed { error }` when the reconnection loop gives up for good, either because `max_attempts` was exhausted or because no address was recorded to reconnect to. Previously the monitor task exited silently in both cases and the client stayed offline with no signal. Reported in issue #123.
- **A failed connect no longer emits `Disconnected` on the custom-TLS path.** `connect_with_tls_and_options` emitted `Disconnected { NetworkError }` when the initial connection failed, while the plain TCP path (correctly) emitted nothing, since the client was never connected. The two paths now agree.

## [mqttv5-cli 0.28.6] - 2026-09-05

### Changed

- Depends on `mqtt5` 0.39, so the CLI's connection-event logging now sees `Connecting`, a reasoned `Disconnected`, and `ReconnectFailed`.

## [mqtt5-wasm 1.4.5] - 2026-09-05

### Changed

- Depends on `mqtt5` 0.39 and `mqtt5-protocol` 0.15.

## [mqtt5-protocol 0.15.0] - 2026-09-05

### Breaking

- **`ConnectionEvent`, `DisconnectReason`, and `ReasonCode` are `#[non_exhaustive]`; `DisconnectReason::ServerClosed` is replaced by `ServerDisconnect(ReasonCode)`.** See mqtt5 0.39.0.
- **`MqttError::ServerDisconnect(ReasonCode)` is added.** The client's packet handlers return it for a broker-sent `DISCONNECT` instead of a `ConnectionError` built from a fixed string, so the reason code survives to the application.

## [mqtt5 0.38.5] - 2026-09-05

### Fixed

- **The broker configuration hot-reload now watches the linked authentication files, not just the main config file.** `HotReloadManager` previously polled only the config file's modification time, so editing an ACL, password, or SCRAM file referenced by the running config (for example via `mqttv5 acl ...`) was not applied until the config file itself changed or the broker received `SIGHUP`. The watcher now also checks `auth_config.acl_file`, `auth_config.password_file`, and `auth_config.scram_file` by content hash and reloads the authentication provider when any of them changes, so ACL and credential edits take effect automatically within the watch interval. Hot-reload still requires the broker to be started with a config file. Reported in discussion #139.

## [mqtt5 0.38.4] - 2026-09-01

### Added

- **`ClientConnectEvent` and `ClientDisconnectEvent` now carry the authenticated `user_id`.** Both broker event structs gain a `user_id: Option<Arc<str>>` field, populated from the client handler's authenticated identity at the connect and disconnect emission sites, mirroring the existing `ClientPublishEvent::user_id`. These are in-process broker→handler callback structs, not wire packets, so this is not an MQTT protocol change and is rolling-upgrade neutral. The field is additive and `None` for unauthenticated connections; default `BrokerEventHandler` implementations are unaffected. This lets a downstream handler emit per-user presence events (client connect/disconnect keyed by authenticated user) without threading identity through a side channel.

## [mqtt5 0.38.3] - 2026-08-16

### Fixed

- **The client now enforces the broker's advertised Receive Maximum on outbound QoS 1 and QoS 2 publishes.** MQTT v5.0 §4.9 requires that a Client MUST NOT send more than the Server's Receive Maximum count of unacknowledged QoS 1 and QoS 2 PUBLISH packets, yet the client publish path never captured the value from the CONNACK and never acquired a send-quota permit before sending: the outbound `FlowControlManager` was constructed once with the default window (65 535) and never reprogrammed, and its `acquire_send_quota`/`acknowledge` API had no callers on the publish path. The only bound on concurrent in-flight publishes was the application's own concurrency. Against a broker advertising a small Receive Maximum (for example mosquitto's default of 20), the client would burst past the window, and a strict peer is entitled to respond with a `ReceiveMaximumExceeded` DISCONNECT. The in-tree broker masked the defect because its own default `server_receive_maximum` is also 65 535 and its inbound check populated no in-flight entry on the immediate-PUBACK QoS 1 path. The client now captures the CONNACK Receive Maximum (absent ⇒ 65 535), rejects a CONNACK advertising a Receive Maximum of 0 as a Protocol Error (`[MQTT-3.2.2-4]`), acquires a send-quota permit before each outbound QoS 1/2 PUBLISH (blocking with backpressure once the window is full), and releases it on PUBACK for QoS 1, on PUBCOMP for QoS 2, and early on an error PUBREC (reason ≥ 0x80). The QoS 2 release point was verified in TLA+ (`specs/tla/outbound-receive-max/`): releasing on a success PUBREC rather than on PUBCOMP lets a fresh PUBLISH exceed the window while the PUBREL/PUBCOMP exchange is still outstanding, which the model refutes as a window-bound violation.

## [mqtt5 0.38.2] - 2026-08-05

### Fixed

- **The broker no longer forwards a publisher's Topic Alias to subscribers.** When a PUBLISH carried a Topic Alias, the broker resolved it to a topic name but left the Topic Alias property on the packet, so live delivery carried it through to subscribers — including subscribers that advertised no Topic Alias Maximum, whose value is therefore zero. This violates `[MQTT-3.1.2-26]`, `[MQTT-3.1.2-27]` and `[MQTT-3.3.2-11]`: a Topic Alias mapping is scoped to a single Network Connection and to the server-to-client direction, so a publisher's alias has no meaning on a subscriber's connection and must not be sent to a client that did not offer to receive one. A subscriber advertising Topic Alias Maximum 2 could receive a delivered PUBLISH carrying Topic Alias 9. Retained, queued and inflight deliveries were unaffected because they rebuild the packet from an explicit field list; only live delivery leaked. `resolve_topic_alias` now strips the Topic Alias property once the topic name is resolved. Reported in issue #130.
- **The broker now sets `TCP_NODELAY` on every accepted TCP connection.** None of the broker's accept paths — plain TCP, TLS, WebSocket, WebSocket over TLS, and cluster — disabled Nagle's algorithm on the socket returned by `accept()`, so broker-to-subscriber delivery ran with Nagle enabled while the client side already set the option. Interacting with the peer's delayed-ACK timer, this added roughly 5 ms to median delivery latency and pinned the tail at the Linux 40 ms delayed-ACK boundary; QUIC was unaffected because it does not run over TCP. MQTT delivery is a stream of small, latency-sensitive writes, which is exactly the case Nagle harms, so the broker now disables it on each accepted socket before wrapping it in a transport. Reported in issue #128.
- **The broker no longer exceeds the client's Maximum Packet Size when attaching a Reason String.** CONNACK, SUBACK, PUBACK, PUBREC and AUTH could carry a Reason String without consulting the Maximum Packet Size the client advertised in CONNECT, which MQTT v5.0 forbids (`[MQTT-3.2.2-19]`, `[MQTT-3.4.2-2]`, `[MQTT-3.5.2-2]`, `[MQTT-3.15.2-2]`). The overrun could be driven by the peer: the "not authorized" PUBACK/PUBREC interpolated the client's own topic name into the Reason String, so a large topic produced a correspondingly large acknowledgement, and a topic of 65 500 bytes overflowed the u16 Reason-String length and dropped the connection with no DISCONNECT. Outbound control packets now pass through a single write-path choke point that omits the Reason String and re-encodes when the packet would exceed the client's limit, and discards the packet only if it still does not fit (`[MQTT-3.1.2-24]`). The capture of the client's Maximum Packet Size was hoisted to before authentication so the enhanced-authentication failure CONNACK — reachable by any peer on a default broker — also honours it. The AUTH-failure Reason String now additionally respects Request Problem Information (`[MQTT-3.1.2-29]`), and the peer's topic name is no longer interpolated into any Reason String. A CONNECT advertising a Maximum Packet Size of 0 — a Protocol Error under MQTT v5.0 3.1.2.11.4 — is now rejected with a Protocol Error CONNACK instead of being accepted as a zero limit that would discard every outbound packet, including the CONNACK itself. Reported in issue #129.

## [mqtt5-protocol 0.14.3] - 2026-08-05

### Added

- **`Properties::remove_topic_alias`** removes the Topic Alias property from a property set. The broker uses it to strip a publisher's inbound Topic Alias after resolving it to a topic name, so the alias is not carried into the message routed to subscribers (see mqtt5 0.38.2).
- **`Properties::remove_reason_string`** removes the Reason String property from a property set. The broker uses it to omit the Reason String from an outbound control packet that would otherwise exceed the client's Maximum Packet Size (see mqtt5 0.38.2).

## [mqttv5-cli 0.28.5] - 2026-07-24

### Added

- **`mqttv5 sub --show-properties` (`-s`)** prints the MQTT v5 properties of each received message alongside its payload, not just the payload. When set, the subscriber renders the delivered `QoS`, the retain flag, and every present property — payload format indicator, message expiry interval, content type, response topic, correlation data (hex), subscription identifiers, and user properties — one per line, followed by the payload. Without the flag the output is unchanged (payload only, or `topic: payload` under `--verbose`).
- **`mqttv5 broker --no-sys-topics` and `--sys-interval <DUR>`** expose the broker's `$SYS` statistics publishing on the command line. `--no-sys-topics` disables `$SYS` publishing (enabled by default); `--sys-interval` sets the publish interval and accepts a bare number of seconds or a duration such as `10s` or `1m` (default `10`). Both map to the existing `BrokerConfig` fields, so an interval of zero while `$SYS` is enabled is still rejected at config validation. Addresses issue #115.

## [mqtt5 0.38.1] - 2026-07-29

### Fixed

- **`ConnectOptions::validate_deferred_ack` now rejects deferred acknowledgement on an MQTT v3.1.1 connection.** Deferred ack depends on two preconditions — a non-zero Session Expiry Interval and a non-zero Receive Maximum — that are carried by CONNECT properties which exist only in MQTT 5.0. On a v3.1.1 connection those properties never reach the wire, so validation passed while the Receive Maximum window stayed unbounded and the broker had no knowledge of the client's intent; a rejected or dropped token then also emitted a v5-shaped PUBACK/PUBREC, malformed on v3.1.1 whose acknowledgements carry no reason code or properties. `validate_deferred_ack` now fails fast with a `Configuration` error when `deferred_ack` is set on any protocol version other than v5, before the session checks. Reported in issue #121.

## [mqtt5 0.38.0] - 2026-07-20

### Added

- **`MqttBroker::quic_local_addr()`**, returning the address the first QUIC endpoint is bound to. This mirrors `local_addr` / `tls_local_addr` / `ws_local_addr` and lets a broker bound to port 0 report the port the OS assigned.
- **Deferred acknowledgement for inbound `QoS` 1 and `QoS` 2 messages, via `MqttClient::subscribe_with_ack` and `AckToken`.** A normal subscription acknowledges each message the moment the client's reader hands it to the application, so the acknowledgement says only "received", not "processed". A deferred subscription instead delivers the message together with a move-only `AckToken` and withholds the acknowledgement — the PUBACK for `QoS` 1, the PUBREC for `QoS` 2 — until the application calls `token.ack()`. `token.reject(reason)` sends an error acknowledgement instead, and dropping the token without resolving it auto-acknowledges with a reason code and logs a warning, so a forgotten token can never wedge the flow. Because the acknowledgement is the broker's cue to advance or release the message, deferring it makes the acknowledgement mean "processed", and the inbound Receive Maximum window becomes real end-to-end backpressure: the broker stops sending once the application's unacknowledged messages fill the window. The feature is opt-in through `ConnectOptions::with_deferred_ack(true)` and is gated at connect time to a persistent session (clean start off, a non-zero Session Expiry Interval) with a non-zero Receive Maximum, because its guarantees depend on the session surviving a reconnect. On such a session a message that is acknowledged is processed exactly once; a message that is *rejected* is at-least-once, because per `[MQTT-4.3.3-9]` a receiver that sends an error acknowledgement must treat any later PUBLISH that reuses the Packet Identifier as a new Application Message, so a lost error acknowledgement followed by a reconnect replay is delivered again. Reject and delivery callbacks must therefore be idempotent. On a reconnect where the broker reports `session_present = 0` (a lost or expired session) the client clears its in-memory de-duplication state and re-sends its deferred-ack subscriptions, so a fresh session starts clean. Formally modelled and machine-checked in `specs/tla/deferred-ack/`. Addresses issues #108 and #110.

### Removed

- **BREAKING: removed the `mqtt5::tasks` module.** It exposed `packet_reader_task`, `keepalive_task`, and `handle_incoming_packet` — a parallel, skeletal client loop that predates `client::direct` and was never wired into the crate at any point in its history. It was public and callable, and was the crate's only public low-level packet-handling entry point, but it had drifted badly from the real implementation and was actively wrong: it delivered duplicate `QoS` 2 messages to the application, applied no inbound flow control (Receive Maximum was unenforced), never decoded payloads through the codec registry, never populated `stream_id`, and treated PINGRESP as a no-op so `keepalive_task` could never detect a dead peer. Keeping it would have meant maintaining a second copy of the crate's most delicate code with no users and no meaningful tests. Use `MqttClient`, which handles all of the above correctly.
- **BREAKING: removed `SessionState::store_pubrec`.** It is superseded by `SessionState::mark_pubrec_pending`, which performs the same insert and additionally reports whether the packet ID was already present. Its name was also ambiguous about direction — it read as "store the PUBREC we received" (outbound) while it meant "record the PUBREC we sent" (inbound).

### Fixed

- **The broker no longer sends a PUBREL after a subscriber rejects an outbound `QoS` 2 PUBLISH.** When a subscriber returned a PUBREC with a Reason Code of `0x80` or greater — rejecting the message — the broker ignored the Reason Code, stored the exchange as awaiting PUBCOMP, and sent a PUBREL anyway, leaving a half-open handshake on a Packet Identifier the subscriber considered finished. Per `[MQTT-4.3.3-4]` a PUBREL is sent only in response to a PUBREC with a Reason Code below `0x80`; an error PUBREC terminates the exchange. The broker now discards the in-flight message, frees the outbound quota, drains any queued messages, and sends no PUBREL. Covered by the conformance test `error_pubrec_from_subscriber_terminates_qos2_no_pubrel`.
- **`QoS` 1 and `QoS` 2 messages are now delivered to subscribers over QUIC.** Under the default per-topic delivery strategy the broker sends a PUBLISH on a server-initiated QUIC data flow, and per the MQoQ specification (§9.1.2) the subscriber's PUBACK/PUBREC must travel back on that same flow. The broker opened the flow as a bidirectional stream but discarded its receiving half, so the acknowledgement had nowhere to land: the subscriber's write failed, delivery was aborted before the application callback ran, and the stream was torn down — silently dropping every subsequent message on that topic, including `QoS` 0. The broker now reads the acknowledgements returned on each server data flow, so the `QoS` 1/2 handshake completes. `QoS` 0 delivery, which needs no acknowledgement, was unaffected.
- **An unreadable file in the storage directory no longer prevents the broker from starting.** Loading a stored item that could not be deserialized returned an error, which failed the retained-message load, which failed router initialization, which made `MqttBroker::run()` return before binding any listener. The broker was then unreachable on every transport with no indication why, and the only recovery was to find and delete the offending file by hand. Because the data in question is written by the broker itself, a single truncated file — from a crash, a full disk, or a partial write — was enough to make a broker permanently unstartable. Persisted state is now treated as untrusted input: a file that cannot be read is renamed with a `.corrupt` extension, reported, and skipped, so the remaining state still loads. This applies to every stored item (retained messages, sessions, queued messages, and inflight messages), and genuine I/O errors still propagate.
- **A configured QUIC listener that cannot bind now fails broker startup instead of being silently disabled.** `MqttBroker::with_config` warned and continued when a QUIC endpoint could not be bound, so the broker started with no QUIC listener and reported itself ready; clients then timed out with no indication why. A QUIC (or cluster QUIC) listener that is configured but binds no endpoint is now a startup error, matching how TCP listeners already behave.
- **Graceful shutdown now releases the QUIC port.** The broker dropped its QUIC endpoints on shutdown but did not close them, so while a client was still connected the underlying UDP socket stayed bound until its connections drained on their own. Restarting the broker on the same address could therefore fail to bind. Shutdown now closes each QUIC endpoint and waits for it to become idle before the accept task exits, so the address is free for an immediate rebind.
- **Concurrent writes to the same stored item can no longer corrupt it.** The temporary file used for an atomic write was named after its destination, so every writer of a given path shared one temporary file. One writer creating it truncated another's in-flight bytes, and the second writer then synced and renamed a zero-length or partial file into place; if the process stopped before its retry, the damage was permanent. This is how a zero-byte retained message could appear despite the write being flushed, synced, and renamed — the write was durable but not isolated. Temporary files are now unique per write, and are removed if the write or rename fails.
- **The client no longer delivers a duplicate `QoS` 2 PUBLISH to the application a second time.** On receiving a PUBLISH whose packet ID already had an outstanding PUBREC, the client re-ran the whole inbound path and dispatched the message to the application again, so the exactly-once guarantee of `[MQTT-4.3.3]` held on the wire but not at the application boundary. This surfaces whenever two PUBLISH packets for the same packet ID arrive before the handshake advances (for example a redelivery after a lost PUBREC, or a session-resume redelivery). Per §4.3.3 "Method A", the receiver must re-send PUBREC for a duplicate but must not re-deliver the Application Message; the client now records its inbound PUBREC state and delivers only on first receipt, while still re-sending PUBREC so the handshake completes. The check and the state update share a single write lock, so the guard also holds under QUIC, which runs one reader task per stream against a shared session. Reported in issue #112.
- **An outbound `QoS` 2 flow can no longer mask an inbound message and cause it to be dropped.** Inbound and outbound `QoS` 2 state shared one map keyed by packet ID, but MQTT packet IDs are independent per direction and both sides allocate from 1. A client that both published and subscribed at `QoS` 2 could therefore have an outbound PUBREL for packet ID *n* make a genuine inbound PUBLISH for packet ID *n* look like a duplicate, silently discarding a live message. Inbound PUBREC state is now tracked separately from outbound PUBREL state, and is cleared with the rest of the session state.
- **Inbound `QoS` 2 messages no longer leak into the outbound retransmission store.** The inbound path stored each received `QoS` 2 PUBLISH into the map used for outbound in-flight publishes, where nothing on the inbound path ever removed it, so every inbound `QoS` 2 message retained a full copy of its payload for the life of the session and was reported in `SessionStats::unacked_publish_count`. Because that map is also keyed by packet ID, an inbound message could overwrite a pending outbound publish with the same ID, and an outbound PUBACK/PUBREC could evict the inbound entry. The store served no purpose: delivery happens on first receipt, so the payload is never needed again. It has been removed.

### Changed

- `SessionStats::unacked_pubrel_count` now counts only outbound PUBRELs awaiting PUBCOMP. It previously also included inbound `QoS` 2 packet IDs awaiting PUBREL, because both shared one map.
- The `test_maximum_packet_size` integration test now configures the limit on the broker instead of the client. It had asserted that a client's own Maximum Packet Size restricts what that client may publish — the behaviour deliberately removed in mqtt5-protocol 0.14.2, since a client's Maximum Packet Size governs what it will *receive*. The test had been failing since that change and went unnoticed because the CI test step runs only `--lib --bins`. It now sets the broker's `max_packet_size`, which is what actually bounds an outbound PUBLISH, and asserts the publish fails with `PacketTooLarge`.

## [mqtt5 0.37.2] - 2026-07-13

### Fixed

- **The broker now includes the Subscription Identifier on retained messages delivered at subscribe time.** Previously, when a client subscribed with a Subscription Identifier to a topic that already had a retained message, the retained message was delivered without the identifier, because the retained-at-subscribe delivery path sent the stored PUBLISH straight to the client and bypassed the routing step that attaches the identifier to live publications. A retained message sent as the result of a matching subscription is a publication of that subscription, so per `[MQTT-3.3.4-3]` / §3.3.2.3.8 it must carry the subscription's Subscription Identifier; live delivery (publish-after-subscribe) already did. The identifier is now attached to each retained message before delivery, matching the live path and other brokers. Reported in issue #113.
- **The broker now downgrades the QoS of retained messages delivered at subscribe time to the subscription's granted QoS.** The same retained-at-subscribe delivery path that bypassed the Subscription Identifier step also skipped the QoS downgrade that live publications receive, so a retained `QoS` 1 message delivered to a `QoS` 0 subscription was sent at `QoS` 1, violating `[MQTT-3.8.4-8]` (the delivered `QoS` is the minimum of the message's `QoS` and the subscription's granted `QoS`). Retained delivery now applies the same `effective_qos` downgrade as the live path.

## [mqtt5 0.37.1] - 2026-07-11

### Fixed

- **The broker now fails startup when a configured bridge is invalid, instead of logging an error and starting anyway.** Previously an invalid bridge (for example one with no topic mappings) was reported at `ERROR` level and then silently dropped, leaving a broker that looked healthy but was not bridging. `BrokerConfig::validate` now validates every entry in `bridges` and rejects duplicate bridge names, so `MqttBroker::with_config` rejects an invalid or conflicting bridge before any listener binds, consistent with how every other broker subsystem (listeners, TLS, QUIC, storage, auth, cluster) fails fast on bad config. The same validation runs on the hot-reload path, so a reload carrying an invalid bridge is rejected and the previous configuration is retained (handled gracefully, no panic). Reported in discussion #102.

## [mqtt5 0.37.0] - 2026-07-11

### Added

- **`$SYS` topic publishing is now configurable via `BrokerConfig`.** Two new fields (with builders `with_sys_topics_enabled` and `with_sys_topics_interval`): `sys_topics_enabled` (default `true`) turns generation on or off entirely, and `sys_topics_interval` (default `10s`) sets the update cadence. When disabled, the broker skips starting the `$SYS` provider so no retained `$SYS` traffic is produced. Previously generation was always on with a hardcoded 10s interval, and the only lever was ACL to restrict reads.
- **The broker can now run without a plaintext TCP listener, enabling TLS-only (or WebSocket/QUIC-only) deployments.** Previously `bind_addresses` was mandatory, so a broker always bound plaintext MQTT. Clearing `bind_addresses` (e.g. `with_bind_addresses(Vec::new())`) now skips the plaintext listener; the broker binds only the transports you configure (`tls_config`, `websocket_config`, `websocket_tls_config`, `quic_config`). `with_config` validates that at least one client-facing listener exists and errors otherwise (inter-node cluster listeners do not count), so the broker can never start listening on nothing — including the case where a configured TLS/WS/QUIC port silently failed to bind. Default behavior is unchanged: the default `bind_addresses` still binds `0.0.0.0:1883` + `[::]:1883`.
- **`MqttBroker::tls_local_addr()`** returns the bound TLS listener address, mirroring the existing `local_addr()` and `ws_local_addr()`. Useful for connecting to a TLS-only broker bound to an ephemeral port.

## [mqtt5 0.36.1] - 2026-07-09

### Fixed

- **The client now honors the broker's Maximum Packet Size advertised in CONNACK.** Previously the client only recorded its own inbound limit and ignored the server's, so an oversized PUBLISH was serialized and sent, the broker closed the connection per `[MQTT-3.2.2-15]`, and the failure surfaced to the application as a bare `NotConnected`. The client now records the server limit on connect and enforces it before sending, so an oversized publish fails locally with `PacketTooLarge { size, max }` (a distinct, non-recoverable error) instead of dropping the connection. The recorded server limit is also cleared when a later CONNACK omits the property, so a stale limit cannot persist across a reconnect or server redirect.
- A QoS 1/2 publish rejected by the packet-size check no longer consumes a packet identifier; the id is now allocated only after the size check passes, keeping the id sequence contiguous.
- A QoS 1/2 publish queued while disconnected (`queue_on_disconnect`) is now size-checked at enqueue time against the last negotiated maximum and rejected with `PacketTooLarge` before it is queued, instead of being acknowledged with `Ok` and then silently discarded. As a last-resort safety net for the rare case where the server advertises a smaller limit on reconnect (after the caller already received `Ok`), a still-oversized queued message is dropped with a warning when the queue is flushed rather than sent raw and dropping the reconnected connection.

### Added

- **`SessionState::reset_server_maximum_packet_size`** clears a previously recorded server Maximum Packet Size.

## [mqtt5-protocol 0.14.2] - 2026-07-09

### Fixed

- **`LimitsManager::effective_maximum_packet_size` no longer clamps outbound packets by the client's own inbound limit.** An outbound PUBLISH is governed solely by the server's advertised Maximum Packet Size; the client's Maximum Packet Size is what it will *receive*, not what it may *send*. The effective maximum is now the server's advertised limit when present (falling back to the client limit only when the server advertises none), so a client that sets a small inbound limit no longer over-restricts its own publishes.

### Added

- **`LimitsManager::reset_server_maximum_packet_size`** clears a previously recorded server Maximum Packet Size.

### Changed

- Documented the semantics of `MqttError::classify` and `RecoverableError`: what "recoverable" means for the retry/backoff layer, and why precondition errors (`NotConnected`), permanent errors (auth/protocol), and AWS IoT connection-limit signals classify as non-recoverable. No behavior change.

## [mqtt5 0.36.0] - 2026-07-08

### Added

- **`broker` cargo feature (enabled by default)** gating the entire broker implementation and its dependency tree (`argon2`, `regex`, `toml`, `hyper`, `hyper-rustls`, `hyper-util`, `http-body-util`). Client-only consumers can now build without the broker's dependencies via `mqtt5 = { version = "0.36", default-features = false }`.

### Changed

- **BREAKING (only for `default-features = false` consumers): the broker is no longer compiled unless the `broker` feature is enabled.** Default builds are unaffected because `broker` is part of the default feature set; consumers who set `default-features = false` and use `mqtt5::broker` must add `features = ["broker"]`. The `turmoil-testing` feature now implies `broker`.

## [mqttv5-cli 0.28.2] - 2026-07-08

### Changed

- Bumped the `mqtt5` dependency requirement to 0.36.

## [mqtt5-wasm 1.4.2] - 2026-07-08

### Changed

- Bumped the `mqtt5` dependency requirement to 0.36; the crate's `broker` feature now enables `mqtt5/broker`.

## [mqtt5 0.35.1] - 2026-07-06

### Changed

- Updated dependencies to their latest compatible versions: `bytes` 1.12, `rand` 0.10.2, `getrandom` 0.4.3, `quinn` 0.11.11, `rustls` 0.23.41, `rustls-pki-types` 1.15, `webpki-roots` 1.0.8, and dev-dependencies `anyhow`/`wasm-bindgen-test`. No API or behavior changes.

## [mqtt5-protocol 0.14.1] - 2026-07-06

### Changed

- Updated `bytes` to 1.12. No API or behavior changes.

## [mqttv5-cli 0.28.1] - 2026-07-06

### Changed

- Updated dependencies to their latest compatible versions: `anyhow` 1.0.103, `getrandom` 0.4.3, `humantime` 2.4, `time` 0.3.53, `quinn` 0.11.11, `rand` 0.10.2, `rustls` 0.23.41.

## [mqtt5-wasm 1.4.1] - 2026-07-06

### Changed

- Updated dependencies to their latest compatible versions: `wasm-bindgen` 0.2.126, `wasm-bindgen-futures` 0.4.76, `js-sys`/`web-sys` 0.3.103, `getrandom` 0.4.3, `bytes` 1.12.

## [mqtt5 0.35.0] - 2026-07-04

### Added

- **`MqttBroker::shutdown_handle()` returns a cloneable `BrokerShutdownHandle`** - obtain the handle before moving the broker into `run()`, then call `handle.shutdown()` from a signal handler or any other task to make `run()` return after completing its graceful shutdown. This is the correct way to trigger shutdown of a running broker; the previous pattern of racing `run()` in a `tokio::select!` dropped the `run()` future without signaling it, leaving the `$SYS` publisher and transport accept loops running as detached tasks.

### Changed

- **BREAKING: `MqttBroker::shutdown()` is now `fn shutdown(&self)` instead of `async fn shutdown(&self) -> Result<()>`** - it now only fires the internal shutdown signal, which is synchronous. The graceful teardown (aborting the `$SYS` task, stopping bridges, joining transport accept loops with a 5s timeout, flushing telemetry) moved into `run()`'s post-signal path, where the spawned tasks actually live. Callers using `broker.shutdown().await?` must drop the `.await` and `?`. The old method was effectively a no-op once `run()` had started, because `run()` had taken ownership of the shutdown sender.

## [mqtt5 0.34.0] - 2026-06-28

### Added

- **Inbound per-client rate and bandwidth limits are now configurable** - `BrokerConfig` gained `max_message_rate_per_client` (messages/sec) and `max_bandwidth_per_client` (bytes/sec), both defaulting to `0` (unlimited). These drive the broker's existing per-client inbound limiters, which were previously hardcoded "off" and unreachable from a config file. The values are hot-reloadable through the existing SIGHUP path. Adding these public fields to `BrokerConfig` (not `#[non_exhaustive]`) is technically breaking for code that constructs it with a struct literal; builder- and `Default`-based construction is unaffected.

### Changed

- **Inbound rate and bandwidth limits are now enforced independently** - `ResourceMonitor::can_send_message` previously short-circuited on `max_message_rate >= 1_000_000`, so the bandwidth limit silently did nothing unless message-rate limiting was also enabled. Each limit is now evaluated on its own (`0 = unlimited`), so `max_bandwidth_per_client` takes effect without also setting a message-rate cap. Default behavior is unchanged: both `0` takes the fast path with no per-message accounting.
- **SCRAM credential store no longer uses a poisoning lock** - `FileBasedScramCredentialStore` switched from `std::sync::RwLock` to `parking_lot::RwLock`, matching the rest of the broker and removing the poison-on-panic footgun on the authentication path. Internal; no public-API impact.

### Removed

- **BREAKING: removed the unenforced memory-limit API** - deleted `ResourceLimits.max_memory_bytes` (public field) and the `ResourceMonitor::get_memory_usage` / `ResourceMonitor::is_memory_limit_exceeded` methods. They were never wired into connection admission, and the estimate was a fixed `connections * 4096` that undercounted real usage; `max_clients` remains the deterministic bound on connection memory. Code referencing these items must drop those references.

## [mqtt5-wasm 1.4.0] - 2026-06-28

### Added

- **Inbound per-client rate and bandwidth limits are now configurable on the wasm broker** - the wasm `BrokerConfig` binding gained `maxMessageRatePerClient` (messages/sec) and `maxBandwidthPerClient` (bytes/sec) setters, both defaulting to `0` (unlimited). They drive the broker's per-client inbound limiter and are applied both on construction and through `updateConfig`, mirroring the new native `mqtt5` 0.34 `BrokerConfig` fields.

### Changed

- **Transitive bump: `mqtt5` 0.34** - picks up the configurable inbound rate/bandwidth limits and the removal of the unenforced memory-limit API. The wasm broker now wires these inbound limits through to its resource monitor; previously it always used the library defaults regardless of config.

## [mqttv5-cli 0.28.0] - 2026-06-28

### Added

- **`generate-config` emits the new inbound limit keys** - the example config produced by `mqttv5 broker generate-config` now includes `max_message_rate_per_client` and `max_bandwidth_per_client` (both `0` = unlimited), matching the new `mqtt5` 0.34 `BrokerConfig` fields.

### Changed

- **Transitive bump: `mqtt5` 0.34** - no other CLI surface changes.

## [mqtt5 0.33.0] - 2026-06-13

### Fixed

- **Broker config required every field to be present** - `BrokerConfig` derived `Deserialize` without a container-level `#[serde(default)]`, so a config file passed to `mqttv5 broker --config` failed to parse if it omitted any non-`Option`, non-defaulted field (e.g. `max_clients`), contradicting the per-field defaults documented in `CLI_USAGE.md`. Added `#[serde(default)]` to `BrokerConfig` and the nested `AuthConfig`, `RateLimitConfig`, `StorageConfig`, and `WebSocketConfig`, so omitted fields (including nested sub-fields) fall back to their `Default` impls. A minimal `{}` config is now valid (issue #85).

### Changed

- **BREAKING: SCRAM credential functions no longer expose `getrandom::Error`** - `ScramCredentials::from_password`, `ScramCredentials::from_password_with_iterations`, `generate_scram_credential_line`, and `generate_scram_credential_line_with_iterations` now return the crate's own `Result<_, MqttError>` (mapping salt-generation failure to `MqttError::Io`) instead of `std::result::Result<_, getrandom::Error>`. This removes the third-party error type from the public API so future `getrandom` bumps are no longer breaking. Callers matching on `getrandom::Error` must switch to `MqttError`; callers using `?` or `anyhow` are unaffected.
- **Bumped `mqtt5-protocol` dependency to 0.14** - pulls in the breaking `hashbrown` 0.17 change (see below).
- **Updated dependencies** - `getrandom` 0.3 → 0.4 (now an internal detail), `sha2` 0.10 → 0.11, `rand` 0.9 → 0.10 (the `random()` method moved to the new `RngExt` trait, updated internally), `toml` 0.9 → 1, `tokio-tungstenite` 0.28 → 0.29, and the OpenTelemetry stack (`opentelemetry`/`opentelemetry_sdk`/`opentelemetry-otlp` 0.31 → 0.32, `tracing-opentelemetry` 0.32 → 0.33). All internal; no further public-API impact.

## [mqtt5-protocol 0.14.0] - 2026-06-13

### Changed

- **BREAKING: bumped `hashbrown` 0.16 → 0.17** - `SubscriptionManager::all()` returns `hashbrown::HashMap<String, Subscription>`, a public return type, so the crate-version change of `HashMap` is SemVer-breaking for consumers that name it.

## [mqtt5-wasm 1.3.3] - 2026-06-13

### Changed

- **Transitive bump: `mqtt5` 0.33 and `mqtt5-protocol` 0.14** - no wasm surface changes; the breaking dependency changes are not re-exported through the wasm API. Also updates own dependencies `getrandom` 0.3 → 0.4, `sha2` 0.10 → 0.11, and `gloo-timers` 0.3 → 0.4.

## [mqttv5-cli 0.27.4] - 2026-06-13

### Changed

- **Transitive bump: `mqtt5` 0.33** - picks up the config-file defaults fix (issue #85) end-to-end. Also updates own dependencies `rand` 0.9 → 0.10, `toml` 0.9 → 1, and `getrandom` 0.3 → 0.4. No CLI surface changes.

## [mqtt5 0.32.2] - 2026-05-20

### Changed

- **Drop unmaintained `rustls-pemfile` dependency** - migrated all PEM parsing to `rustls-pki-types::pem::PemObject` (already implemented by `CertificateDer` and `PrivateKeyDer`). Closes [RUSTSEC-2025-0134](https://rustsec.org/advisories/RUSTSEC-2025-0134.html). As a side effect, private-key loading now accepts PKCS#8, PKCS#1 (RSA), and SEC1 (EC) sections in one pass instead of three sequential format probes, and respects file order when multiple key types are present (issue #82, PR #83).

## [mqtt5 0.32.1] - 2026-05-17

### Fixed

- **Broker ignored its own `ServerKeepAlive` override for read timeout** - when `BrokerConfig.server_keep_alive` was set, the broker wrote the overridden value into CONNACK ([MQTT-3.2.2-22]) but kept computing its read timeout (`keep_alive * 1.5`) from the client's *original* CONNECT value. A client requesting 600s against a broker configured for 1s would not be disconnected for ~900s. The broker now updates `self.keep_alive` at the same point as the CONNACK property write so read timeouts and the keep-alive enforcement interval both reflect the negotiated value. Also corrects `server_keep_alive = Some(0)`: previously the broker still enforced the client's non-zero interval; now the zero override actually disables broker-side enforcement (issue #80, PR #81).

## [mqttv5-cli 0.27.3] - 2026-05-16

### Changed

- **Bump `mqtt5` dep to `0.32`** - transitive bump for the breaking `ConnectionEvent::Connected` field addition. No CLI surface changes.

## [mqtt5-wasm 1.3.2] - 2026-05-16

### Changed

- **Bump `mqtt5` dep to `0.32` and `mqtt5-protocol` to `0.13`** - transitive bump for the breaking `ConnectionEvent::Connected` field addition. No wasm surface changes.

## [mqtt5 0.32.0] - 2026-05-16

### Changed

- **BREAKING: `ConnectionEvent::Connected` gained `keep_alive: Duration`** - exposes the broker-negotiated keep-alive interval from CONNACK to event consumers. Existing match arms that destructure the variant must be updated.

### Added

- **Honor MQTT v5 ServerKeepAlive negotiation** - the client now adopts the broker-supplied keep-alive interval from the CONNACK `Server Keep Alive` property when present ([MQTT-3.2.2-22]), driving PINGREQ cadence and read timeouts off the negotiated value rather than the requested one. The originally configured interval is preserved on `ConnectOptions::keep_alive` so subsequent CONNECTs re-negotiate from the user's intent. New `MqttClient::keep_alive() -> Duration` accessor exposes the current effective value.

## [mqtt5-protocol 0.13.0] - 2026-05-16

### Changed

- **BREAKING: `ConnectionEvent::Connected` variant gained `keep_alive: Duration`** - carries the broker-negotiated keep-alive interval out to event consumers. Adding a field to a public enum variant is a SemVer-major change.

### Added

- **`Properties::get_server_keep_alive() -> Option<u16>`** - getter for the v5 `ServerKeepAlive` CONNACK property, symmetric with the existing `set_server_keep_alive` setter.

## [mqtt5-wasm 1.3.1] - 2026-05-15

### Fixed

- **Retained message properties dropped (wasm broker)** - pulls in the `mqtt5 0.31.5` fix for issue #77. The wasm broker uses the same `broker::storage::RetainedMessage` as the native broker and shared the same v5-property loss on retained delivery to late subscribers; transitively fixed by the upstream change.

## [mqtt5 0.31.5] - 2026-05-15

### Fixed

- **Retained message properties dropped** - `response_topic`, `correlation_data`, `content_type`, `user_properties`, and `payload_format_indicator` were stripped when a retained message was stored and never restored on delivery to a late subscriber (issue #77). `broker::storage::RetainedMessage` had no fields for them; added the fields (each `#[serde(default)]` for file-backend back-compat) and routed extraction/restoration through a shared `V5PublishProps` helper now used by both `RetainedMessage` and `InflightMessage`.

### Deprecated

- **`session::retained::{RetainedMessage, RetainedMessageStore}` and `SessionState::{store_retained_message, get_retained_messages, retained_messages}`** - the session-level retained store is unused by the broker (the broker uses `broker::storage::RetainedMessage`). Scheduled for removal in 0.32.0.

## [mqttv5-cli 0.27.2] - 2026-04-13

### Fixed

- **OTel ignored with --config** - OpenTelemetry env vars (`MQTT5_OTEL_ENDPOINT`, `MQTT5_OTEL_SERVICE_NAME`, `MQTT5_OTEL_SAMPLING`) were only applied in the CLI-args code path; when using `--config <file>`, the OTel setup was skipped entirely because `opentelemetry_config` is `#[serde(skip)]` and the env var merge lived inside `create_interactive_config()`. Moved OTel initialization to `execute_run()` so it applies regardless of config source.

## [mqtt5 0.31.4] - 2026-04-12

### Fixed

- **WSS ALPN mismatch** - WebSocket TLS listener now advertises `http/1.1` ALPN instead of `mqtt`, allowing browsers to complete the TLS handshake on the WSS port

## [mqtt5 0.31.3] - 2026-04-11

### Fixed

- **Conformance test fixes** - fix 9 conformance test failures verified against Mosquitto (test parsing bug, spec ambiguity adjustments)
- **QUIC integration test hardening** - replace ad-hoc sleeps with `ready_receiver()`, fix port conflicts, add graceful connection failure handling
- **Conformance platform** - vendor-neutral conformance test platform with `#[conformance_test]` proc-macro and CLI runner supporting in-process and external SUT testing
- **FileBackend deadlock** - fix `get_session()` deadlock caused by Rust 2021 `if let` temporary lifetime holding read guard across write lock

## [mqtt5 0.31.2] - 2026-04-09

### Fixed

- **Reconnect lifecycle hardening** - connection epoch guards prevent stale keepalive/reader tasks from disconnecting newer connections; QUIC close frame now carries semantic reason (`reconnect` vs `disconnect`); subscription restore no longer duplicates on reconnect
- **Epoch and pending-channel helpers consolidated** - `owns_current_connection` and `mark_disconnected_if_current` moved to single source in keepalive module; `clear_pending_if_current` inlined into `PacketReaderContext`

## [mqttv5-cli 0.27.0] - 2026-03-29

### Added

- **Environment variable support for all CLI flags** - Every flag on `broker`, `pub`, and `sub` subcommands can now be set via `MQTT5_` prefixed environment variables (e.g., `MQTT5_HOST`, `MQTT5_TLS_CERT`, `MQTT5_NON_INTERACTIVE`). CLI flags take precedence over env vars. Broker bind addresses use `MQTT5_BIND`, `MQTT5_TLS_BIND`, `MQTT5_WS_BIND`, `MQTT5_WS_TLS_BIND`, and `MQTT5_QUIC_BIND` to avoid collision with the client `MQTT5_HOST` (hostname). Repeatable flags accept comma-separated values from env vars. Dockerfile sets `MQTT5_NON_INTERACTIVE=true` by default.

## [mqtt5 0.31.1] - 2026-03-27

### Added

- **OpenTelemetry span instrumentation** - distributed tracing spans across broker hot paths behind `#[cfg(feature = "opentelemetry")]`: connect, disconnect, publish, subscribe, unsubscribe, QoS handshake (puback/pubrec/pubrel/pubcomp), will message, route, deliver (regular and shared subscriptions), and bridge forward
- **OpenTelemetry metrics bridge** - `MetricsBridge` registers 10 observable instruments (clients connected/total/maximum, messages sent/received, publish sent/received, bytes sent/received, uptime) that read `BrokerStats` atomics via OTLP periodic export
- **Telemetry provider lifecycle** - `OnceLock`-stored `SdkTracerProvider` and `SdkMeterProvider` with `shutdown_telemetry()` that flushes and shuts down both providers on broker shutdown
- `TelemetryConfig::with_metrics_enabled()` builder method and `init_meter_provider()` for OTLP metric export setup

## [mqtt5 0.30.0] - 2026-03-24

### Added

- **Optional transport features** - QUIC and WebSocket transports are now behind cargo feature flags (`transport-quic`, `transport-websocket`), both enabled by default for backward compatibility
  - `cargo add mqtt5 --no-default-features` gives TCP/TLS only, with no quinn or tungstenite dependencies
  - Modules gated at declaration site — disabled transports simply don't exist rather than providing stubs
  - Clear compile-time errors when attempting to use a disabled transport (e.g., `ws://` URL without `transport-websocket`)
  - Broker rejects config requesting disabled transports with descriptive error messages

## [mqtt5-protocol 0.12.0] / [mqtt5 0.29.0] - 2026-03-20

### Added

- **QUIC error code enums** - `QuicConnectionCode` (5 variants) and `QuicStreamCode` (16 variants) for typed QUIC APPLICATION_CLOSE and RESET_STREAM codes per MQTT-next §12
- **Error tolerance levels** - `handle_stream_error()` implements graduated response based on `FlowFlags.err_tolerance` per MQTT-next §11: Level 0 closes connection, Level 1 resets stream and discards flow, Level 2 resets stream but preserves flow state for recovery
- **Quinn error parsing** - `QuicCloseReason`, `StreamResetReason`, `StreamStopReason` enums with `parse_connection_error()`, `parse_read_error()`, `parse_write_error()` for structured QUIC error diagnostics
- **STOP_SENDING on data stream errors** - Broker sends STOP_SENDING with `IncompletePacket` code when a data stream read fails
- 7 new `ReasonCode` variants: `MqoqPersistentTopic`, `MqoqOptionalHeader`, `MqoqFlowPacketCancelled`, `MqoqFlowRefused`, `MqoqDiscardState`, `MqoqServerPushNotWelcome`, `MqoqRecoveryFailed`
- `ReasonCode::to_quic_stream_code()` and `ReasonCode::from_quic_stream_code()` conversions

### Changed

- **BREAKING: `MqoqProtocolError` renamed to `MqoqNotFlowOwner`** to match spec naming
- All `conn.close()` and `send.reset()` calls now use typed error codes instead of hard-coded `0u32` / `0xC1`

## [mqtt5 0.28.0] / [mqttv5-cli 0.25.0] - 2026-03-19

### Added

- **QUIC 0-RTT connection resumption** - Reconnecting clients can skip the TLS handshake round trip per MQTT-next §8.1
  - Broker `enable_early_data` config sets `max_early_data_size` and `send_half_rtt_data` on rustls `ServerConfig`
  - Client caches `quinn::ClientConfig` (session ticket store) across reconnections for `Connecting::into_0rtt()`
  - Automatic 1-RTT fallback when no session ticket exists or server rejects early data
  - `MqttClient::was_zero_rtt()` reports whether the current connection used 0-RTT
  - `--quic-early-data` CLI flag on broker, pub, sub, and bench commands

## [mqtt5 0.27.0] / [mqttv5-cli 0.24.0] - 2026-03-18

### Added

- **Discard flow state at peer** - Client can force the broker to discard flow state per MQoQ §9.16
  - `MqttClient::discard_flow(flow_id)` opens bidirectional QUIC stream with `clean_start=1` and all persistent flags cleared
  - Broker `accept_bi` loop dispatches to `spawn_discard_handler` which validates the discard signal, removes the flow from `FlowRegistry`, and responds with FIN
  - `FlowFlags::is_discard_signal()` and `FlowFlags::discard()` for detecting and constructing discard signals
  - Non-discard bidirectional streams are reset with error code `0xC1` (`ERROR_NO_FLOW_STATE`)

### Changed

- Refactored `run_quic_handler_inner` into `spawn_datagram_reader`, `spawn_bi_accept_loop`, `spawn_uni_accept_loop` helpers

## [mqtt5 0.26.0] - 2026-03-18

### Added

- **ALPN negotiation for MQTT-next** - Client and broker negotiate `MQTT-next` vs `mqtt` ALPN per MQoQ §7.4
  - Broker advertises both `MQTT-next` and `mqtt` ALPNs; clients requesting Advanced Multistreams get `MQTT-next`
  - Client offers `["MQTT-next", "mqtt"]` when `enable_flow_headers` is true, `["mqtt"]` otherwise
  - Negotiated ALPN read from `HandshakeData` after QUIC handshake; downgrade logged as warning
  - Flow headers gated on successful `MQTT-next` negotiation — never sent to peers that didn't negotiate it

### Changed

- **BREAKING: `QuicTransport::into_split()` return type** - Returns `QuicSplitResult` struct instead of 6-element tuple
- **`QuicStreamManager` now configured with flow header state** from `QuicSplitResult` (flow_headers, flow_expire_interval, flow_flags)

## [mqtt5 0.25.0] / [mqttv5-cli 0.23.0] / [mqtt5-wasm 1.3.0] - 2026-03-15

### Added

- **QUIC connection migration** - Client and server support for seamless network address changes
  - `MqttClient::migrate()` triggers connection migration via `Endpoint::rebind()` to a new UDP socket
  - Server-side detection via `ClientHandler::check_quic_migration()` polling `Connection::remote_address()` after each packet
  - `ResourceMonitor::update_connection_ip()` atomically transitions per-IP connection tracking
  - All streams, subscriptions, and sessions survive migration transparently
  - Non-QUIC transports return a descriptive error; not-connected state returns `NotConnected`

## [mqtt5-protocol 0.11.0] / [mqtt5 0.24.0] / [mqttv5-cli 0.22.0] / [mqtt5-wasm 1.2.0] - 2026-03-14

### Added

- **Server redirect via CONNACK** - Load balancer support using MQTT v5.0 `UseAnotherServer` (0x9C) reason code
  - `LoadBalancerConfig` with consistent-hash backend selection based on client ID
  - `BrokerConfig::with_load_balancer()` and `--load-balancer-backend` CLI flag (repeatable)
  - Client automatically follows up to 3 redirect hops
  - Both `UseAnotherServer` and `ServerMoved` (0x9D) reason codes handled
  - WASM broker support via `addLoadBalancerBackend()`/`clearLoadBalancerBackends()` on `BrokerConfig`
  - WASM client returns structured `{type: "redirect", url: "..."}` error for application-level handling
  - `MqttError::UseAnotherServer` variant for clean redirect error propagation
  - TLS redirect preserves CA certificate configuration across redirect hops
  - Empty client IDs distribute across backends via monotonic counter (not static hash)

### Fixed

- **`select_backend` panic on empty backends** - Returns `Option<&str>` instead of indexing empty vec

## [mqtt5-protocol 0.10.0] / [mqtt5 0.23.0] / [mqttv5-cli 0.21.0] / [mqtt5-wasm 1.1.0] - 2026-03-13

### Added

- **Per-client outbound rate limiting** - `max_outbound_rate_per_client` config limits messages/second delivered to each subscriber; hot-reloadable via SIGHUP (native) and config change (WASM)
- **`PublishAction` event hooks** - `on_client_publish` now returns `PublishAction` (`Continue`, `Handled`, `Transform`) for intercepting and modifying publishes before routing
- **`ServerDeliveryStrategy` config** - Broker-side QUIC delivery strategy (`ControlOnly`, `PerTopic`, `PerPublish`) replaces client-driven stream strategy for server-to-client data paths
- **Datagram type discrimination** - QUIC datagram receiver distinguishes MQTT packets from non-MQTT datagrams instead of treating all as errors
- **Unidirectional QUIC streams** - Data streams changed from bidirectional to unidirectional for server-to-client delivery, reducing resource overhead
- **QUIC flow control tuning** - Configurable stream receive window (256KB), connection receive window (1MB), and send window (1MB)
- **Stale subscription cleanup** - Router periodically removes subscriptions for disconnected clients during storage cleanup cycle
- **`--quic-delivery-strategy` CLI flag** - Broker CLI option to set server delivery strategy
- **`--trace-dir` bench flag** - Per-message trace CSV output for latency analysis with topic, sequence, stream ID, and timing columns
- **Bench HOL blocking metrics** - `inter_topic_spread`, `detrended_correlation`, `spike_isolation_ratio`, and `inter_arrival_cluster_ratio` metrics in HOL mode JSON output
- **Bench payload sequence numbers** - Raw payload format now encodes a 4-byte sequence number at offset 8 for message ordering analysis
- **WebSocket bridge support** - WASM broker `addBridgeWebSocket()` and `BridgeConnection.connect_ws()` for WebSocket-based bridge connections

### Changed

- **BREAKING: `PublishPacket.stream_id`** - New `stream_id: Option<u64>` field on `PublishPacket` and `Message` (mqtt5-protocol)
- **BREAKING: `on_client_publish` return type** - Changed from `Pin<Box<Future<Output = ()>>>` to `Pin<Box<Future<Output = PublishAction>>>`
- **BREAKING: `QuicStreamManager::open_data_stream`** - Returns `SendStream` instead of `(SendStream, RecvStream)` (unidirectional streams)
- **`DataPerSubscription` deprecated** - Client-side `StreamStrategy::DataPerSubscription` marked deprecated; use `ServerDeliveryStrategy::PerTopic` instead
- **`BrokerConfig` new fields** - `max_outbound_rate_per_client: u32` and `server_delivery_strategy: ServerDeliveryStrategy` added with defaults

### Fixed

- **File backend queue filename collision** - Queue filenames now use a global atomic sequence counter instead of `timestamp % 1_000_000`, preventing overwrites when multiple messages are queued in the same millisecond

## [mqtt5-wasm 1.0.0] - 2026-03-02

### Changed

- **BREAKING: camelCase JS API** - All exported types, methods, properties, and parameter names now follow JavaScript conventions
  - Types: `WasmBroker` → `Broker`, `WasmMqttClient` → `MqttClient`, `WasmBrokerConfig` → `BrokerConfig`, etc.
  - Methods: `connect_with_options` → `connectWithOptions`, `subscribe_with_callback` → `subscribeWithCallback`, etc.
  - Properties: `config.max_clients` → `config.maxClients`, `config.allow_anonymous` → `config.allowAnonymous`, etc.
  - See [MIGRATION-1.0.md](crates/mqtt5-wasm/MIGRATION-1.0.md) for the complete rename mapping

## [mqtt5 0.22.10] / [mqtt5-wasm 0.10.11] / [mqttv5-cli 0.20.7] - 2026-02-28

### Added

- **Server-side per-topic QUIC stream delivery** - Broker routes publishes to topic-specific QUIC streams via `ServerStreamManager`, enabling independent multiplexing per topic
- **Bench tool `--payload-format` flag** - Compare serialization overhead with raw, json, bebytes, and compressed-json payload formats
- **Bench tool HOL-blocking mode improvements** - Rate-limited publishing (`--rate`) for clean inter-topic correlation measurement
- **SSH keepalive in experiment scripts** - Prevents SSH timeout on long-running remote bench sessions

### Changed

- **QUIC client endpoint lifecycle** - `into_split()` returns the endpoint; disconnect uses `wait_idle` with timeout instead of fixed sleep, adapting to actual RTT
- **Experiment infrastructure** - Bench connections use stable internal VPC IP; SSH/SCP use external IP separately

## [mqtt5-protocol 0.9.9] / [mqtt5 0.22.9] / [mqtt5-wasm 0.10.10] / [mqttv5-cli 0.20.6] / [mqtt5-conformance 0.1.0] - 2026-02-20

### Added

- **mqtt5-conformance crate** - MQTT v5.0 OASIS specification conformance test suite
  - 197 tests across 22 test files covering sections 1, 3, 4, and 6
  - Tracks all 247 normative `[MQTT-x.x.x-y]` statements in a structured TOML manifest
  - Raw TCP packet builder (`RawMqttClient`, `RawPacketBuilder`) for malformed input testing
  - In-process `ConformanceBroker` harness with memory-backed storage on random loopback port
  - Machine-readable (JSON) and human-readable coverage report generation
- **Inbound receive maximum enforcement** - Broker sends DISCONNECT 0x93 when client exceeds receive maximum [MQTT-3.3.4-8]
- **`Properties::get_maximum_packet_size()`** - Property accessor for Maximum Packet Size

### Fixed

- **DUP flag propagation** - Router no longer propagates publisher's DUP flag to subscribers; resets to false before forwarding [MQTT-3.3.1-1]
- **PUBCOMP reason codes** - PUBCOMP now returns `PacketIdentifierNotFound` when PUBREL arrives for non-existent packet ID instead of always sending Success [MQTT-3.7.2-1]
- **Will message suppression** - DISCONNECT with reason code 0x04 (`DisconnectWithWillMessage`) now correctly preserves the will message [MQTT-3.14.4-3]
- **Queued message drain data loss** - Messages are no longer removed from storage before successful transmission; unsent messages are re-queued
- **WASM UNSUBACK reason codes** - WASM broker now returns `NoSubscriptionExisted` when unsubscribing from non-existent subscription [MQTT-3.11.3-1]
- **CONNACK v3.1.1 construction** - Fixed CONNACK packet builder to use protocol-version-aware encoding for v3.1.1 clients
- **DUP+QoS0 rejection** - Reject PUBLISH with DUP=1 and QoS=0 as malformed [MQTT-3.3.1-2]
- **Will QoS validation** - Reject CONNECT when Will QoS exceeds server maximum via CONNACK 0x9A [MQTT-3.2.2-11]
- **Will Retain validation** - Reject CONNECT with Will Retain=1 when retain not supported via CONNACK 0x9B [MQTT-3.2.2-10]
- **Subscription Identifier on PUBLISH** - Reject client-sent PUBLISH containing Subscription Identifier property [MQTT-3.3.4-6]
- **Response topic validation** - Validate Response Topic contains no wildcard characters [MQTT-3.3.2-11]
- **ShareName validation** - Reject shared subscriptions with malformed or wildcard-containing ShareName [MQTT-3.8.3-4]
- **NoLocal on shared subscriptions** - Send DISCONNECT 0x82 when NoLocal=1 on shared subscription [MQTT-3.8.3-4]
- **Topic filter syntax validation** - Validate topic filter syntax for both regular and shared subscriptions [MQTT-3.8.3-1]

## [mqtt5-protocol 0.9.8] / [mqtt5 0.22.8] / [mqtt5-wasm 0.10.9] / [mqttv5-cli 0.20.5] - 2026-02-16

### Security

- **Max packet size enforcement** - Enforce max packet size before buffer allocation in all packet read paths (native + WASM), preventing OOM from malicious remaining-length fields
- **CompositeAuthProvider authorization modes** - `AuthorizationMode` enum (`PrimaryOnly`/`Or`/`And`) with safe `PrimaryOnly` default — fallback provider no longer silently grants access
- **Read timeouts** - Added read timeouts to `handle_packets` (keepalive × 1.5) and `handle_packets_no_keepalive` (300s zombie guard) to prevent idle connection resource exhaustion
- **Decompression bomb limits** - `max_decompressed_size` (default 10MB) on all 4 codec structs (native gzip/deflate, WASM gzip/deflate) to block decompression bombs
- **Per-username rate limiting** - Auth rate limiter now tracks both IP and username, blocking credential stuffing attacks that rotate source IPs
- **ConnectPacket password redaction** - `ConnectPacket` and `ConnectOptions` (mqtt5-protocol) now use custom `Debug` impls that print `[REDACTED]` instead of raw password bytes, preventing credential leakage via `{:?}` formatting
- **EnhancedAuthResult auth_data redaction** - `EnhancedAuthResult` now uses a custom `Debug` impl that prints `<N bytes>` instead of raw authentication exchange data (SCRAM challenges, JWT tokens)
- **QUIC packet debug log sanitized** - QUIC data stream reader now logs only the packet type name at `debug!` level instead of the full packet contents, preventing payload and credential exposure in debug logs
- **Password file parse error log sanitized** - Malformed password/certificate file lines are no longer included in warning log messages, preventing accidental exposure of hashes or secrets on format errors

### Added

- **`Packet::packet_type_name()`** - Returns the MQTT packet type as a static string (e.g., `"CONNECT"`, `"PUBLISH"`) for safe logging without exposing packet contents

### Changed

- **WASM reconnect defaults** - `max_attempts` defaults to 20 (was unlimited); WebSocket URL scheme validated; warning logged for credentials over `ws://`
- **Resource monitor locks** - Switched to `parking_lot::RwLock` (no lock poisoning)
- **ALPN protocol validation** - Invalid ALPN protocols are filtered with a warning instead of panicking

## [mqtt5 0.22.7] - 2026-02-14

### Fixed

- **File backend atomic write race** - Fixed race condition where concurrent `remove_dir_all` could delete the temp file between write and rename, causing ENOENT errors when queuing messages for offline clients

## [mqtt5 0.22.6] / [mqtt5-wasm 0.10.8] - 2026-02-13

### Added

- **Browser connectivity detection** - WASM client detects browser online/offline state during reconnection
  - `on_connectivity_change(callback)` fires when the browser goes online or offline
  - `is_browser_online()` returns current network state synchronously
  - Reconnection pauses while offline (no wasted retries) and resumes immediately when network returns
  - Backoff resets after a network outage since the failure was connectivity, not server rejection
- **Connectivity detection example** - New `connectivity-detection` example demonstrating online/offline handling

### Fixed

- **Flaky session security tests** - Replaced millisecond-precision timestamps with atomic counter for temp file naming, preventing filename collisions when concurrent tests execute within the same millisecond
- **Release workflow artifacts** - Fixed GitHub Actions release workflow to correctly flatten artifact directories before uploading to the release

## [mqtt5-protocol 0.9.7] / [mqtt5 0.22.5] / [mqtt5-wasm 0.10.6] / [mqttv5-cli 0.20.4] - 2026-02-12

### Added

- **`x-mqtt-client-id` injection** - Broker injects publisher's MQTT client_id as `x-mqtt-client-id` user property on every PUBLISH (strips client-supplied values first to prevent spoofing). Applies to normal publishes, will messages, and bridge paths in both native and WASM brokers
- **Echo suppression** - Configurable delivery suppression when a user property value matches the subscriber's client_id
  - `EchoSuppressionConfig` with `enabled` and `property_key` (default `x-origin-client-id`)
  - Defaults to `x-origin-client-id` (not `x-mqtt-client-id`) because intermediaries like MQDB republish with their own client_id — only the application-layer origin property tracks the real causation chain
  - Hot-reloadable via SIGHUP (native) and `update_config()` (WASM)
  - `BrokerConfig::with_echo_suppression()` and `WasmBrokerConfig` setters
- **`Properties::get_user_property_value()`** - Single-value user property lookup by key

### Changed

- Router construction extracted to `MqttBroker::build_router()` for reuse between init and reload paths

### Fixed

- **CLI TLS broker tests** use `--storage-backend memory` instead of default file backend, preventing failures from stale/corrupt storage left by prior runs

## [mqtt5 0.22.4] / [mqtt5-wasm 0.10.5] - 2026-02-10

### Security

- **JWT exp claim enforcement** - Tokens without `exp` (expiration) claim are now rejected instead of being treated as never-expiring. Applies to both `JwtAuthProvider` and `FederatedJwtAuthProvider`
- **JWT sub claim enforcement** - Tokens without `sub` (subject) claim are now rejected instead of defaulting to empty string identity
- **JWT algorithm confusion prevention** - Verifier selection now uses `kid` (key ID) header matching instead of trusting the `alg` header from untrusted tokens. Single-verifier configurations ignore the header algorithm entirely
- **Session-to-user binding** - Sessions now store the authenticated `user_id`. On reconnect with `clean_start=false`, the broker rejects the connection if the reconnecting user doesn't match the session owner
- **ACL re-check on session restore** - When restoring subscriptions from a previous session, each topic filter is re-authorized against current ACL rules. Subscriptions that no longer pass authorization are pruned
- **Certificate auth transport guard** - `cert:` prefixed client IDs are now rejected at the transport layer unless the connection has a verified TLS client certificate. Prevents spoofing certificate identity over plain TCP, WebSocket, or QUIC connections
- **Certificate auth fingerprint validation** - `CertificateAuthProvider` now validates TLS peer certificate fingerprints against registered fingerprints instead of trusting `cert:` prefix in client IDs. Fingerprints must be exactly 64 hex characters
- **SCRAM state collision fix** - SCRAM authentication now rejects concurrent authentication attempts for the same `client_id`, preventing auth state from being clobbered
- **QUIC bridge TLS verification** - QUIC bridges now default to certificate verification enabled (`secure: true`), matching QUIC's mandatory TLS requirement
- **WebSocket path enforcement** - Requests to non-configured WebSocket paths now return HTTP 404 instead of silently accepting the connection
- **WebSocket Origin validation** - New `allowed_origins` configuration on `WebSocketServerConfig` for Cross-Site WebSocket Hijacking (CSWSH) prevention. When set, connections without a matching `Origin` header are rejected with HTTP 403
- **Bridge config password redaction** - `BridgeConfig` Debug output now prints `[REDACTED]` instead of the plaintext password
- **Password field redaction in logs** - Auth provider tracing instrumentation now skips password fields to prevent credential leakage in logs
- **NoVerification struct restricted** - `NoVerification` (TLS certificate bypass) changed from `pub` to `pub(crate)` to prevent accidental misuse by downstream crates
- **Topic name validation on publish** - Broker now validates topic names on incoming PUBLISH packets after topic alias resolution, rejecting invalid topics before routing
- **Topic filename bijective encoding** - File storage backend replaced `_slash_` topic-to-filename encoding with percent-encoding (`/` → `%2F`, `%` → `%25`), preventing collisions between topics like `a/b` and `a_slash_b`
- **fsync for file storage durability** - Atomic file writes now call `sync_data()` before rename, ensuring data reaches disk before the old file is replaced
- **SCRAM password zeroization** - Client-side SCRAM password storage now uses `Zeroizing<String>` which automatically zeros memory on drop
- **Regex compilation caching** - JWT claim pattern regexes are now compiled once at deserialization time instead of on every authentication attempt. Invalid regex patterns fail at config load
- **innerHTML XSS prevention** - All 19 WASM example HTML files replaced `innerHTML +=` with safe DOM manipulation (`createElement` + `textContent` + `appendChild`)
- **WASM enhanced auth user_id propagation** - Fixed missing `user_id` capture in WASM broker's enhanced auth success path
- **Packet ID collision prevention** - After restoring inflight messages on reconnect, the broker now scans both `outbound_inflight` and `inflight_publishes` maps to advance the packet ID counter past any occupied IDs, preventing collisions in both native and WASM brokers
- **Session user binding hardened** - Anonymous-to-authenticated and authenticated-to-anonymous session mismatches are now correctly rejected (previously only authenticated-to-different-authenticated was caught)

### Fixed

- **InflightMessage expiry survives serialization** - Replaced `#[serde(skip)]` `expires_at` with serializable `expires_at_secs` (epoch seconds) plus an in-memory cache, so expiry is preserved across file backend round-trips

### Changed

- **MemoryBackend inflight storage** - Inflight messages now stored in `HashMap<(u16, InflightDirection), InflightMessage>` per client instead of `Vec<InflightMessage>`, giving O(1) insert/remove/lookup instead of O(n) linear scan

## [mqtt5 0.22.3] / [mqtt5-wasm 0.10.5] - 2026-02-10

### Added

- **QoS 2 inflight persistence** - Broker persists in-flight QoS 2 messages across client reconnections
  - `InflightMessage` struct stores decomposed publish data with direction (Inbound/Outbound) and phase (AwaitingPubrec/AwaitingPubrel/AwaitingPubcomp)
  - `StorageBackend` trait extended with `store_inflight_message`, `get_inflight_messages`, `remove_inflight_message`, `remove_all_inflight_messages`
  - `MemoryBackend` and `FileBackend` implementations for inflight storage
  - On reconnect with `clean_start=false`, broker resends outbound PUBLISH (DUP=1) or PUBREL and restores inbound inflight state
  - `clean_start=true` clears all inflight messages
  - Message expiry tracking for inflight messages with automatic cleanup
  - Applies to both native and WASM brokers

- **WASM outbound inflight tracking** - WASM broker now tracks outbound QoS 2 messages
  - Assigns packet IDs and persists outbound inflight state in the forward loop
  - `handle_pubrec`/`handle_pubcomp` update and remove inflight storage
  - `resend_inflight_messages` on session restore

- **QoS 2 recovery demo** (`examples/qos2-recovery/`) - Interactive browser demo showing QoS 2 mid-flight recovery after connection interruption

## [mqtt5 0.22.2] / [mqtt5-wasm 0.10.4] - 2026-02-10

### Fixed

- **Missing `user_id` in enhanced auth success paths** - JWT-authenticated clients now correctly propagate identity downstream
  - Enhanced auth (JWT) success paths never captured `result.user_id` into `self.user_id`, so `inject_sender()` inserted `None` for JWT clients
  - Fixes immediate enhanced auth success, multi-step Continue→Success, and re-authentication success
  - Password auth was unaffected (already captured `user_id` correctly)

## [mqtt5-protocol 0.9.5] / [mqtt5 0.22.1] / [mqtt5-wasm 0.10.3] / [mqttv5-cli 0.20.3] - 2026-02-01

### Security

- **Will message ACL enforcement** - Will messages now checked against ACL at publish time
  - Previously, will messages bypassed `authorize_publish()` entirely, allowing any authenticated client to publish to any topic by setting it as their will topic and disconnecting abnormally
  - All three will paths enforced: immediate (no delay), immediate (delay=0), and delayed (delay>0)
  - Delayed wills re-check ACL after the delay timer, catching rule changes between connect and disconnect
  - Applies to both native and WASM brokers

- **`x-mqtt-sender` identity injection** - Broker injects authenticated username as `x-mqtt-sender` user property on all PUBLISH packets
  - Strips any client-supplied `x-mqtt-sender` properties before injecting the real identity
  - Applies to both normal publishes and will messages
  - Prevents sender identity spoofing

- **`%u` ACL substitution hardened against wildcard injection** - Rejects usernames containing `+`, `#`, or `/` characters
  - Without this, a username like `+` would expand `$DB/u/%u/#` into `$DB/u/+/#`, matching all users' namespaces

### Added

- **`%u` ACL pattern substitution** - ACL topic patterns can use `%u` as a placeholder for the authenticated username
  - Enables per-user topic namespacing: `user * topic $DB/u/%u/# permission readwrite`
  - Works in both direct ACL rules and role-based rules
  - Anonymous clients never match `%u` patterns

- **Will message property forwarding** - Will messages now carry all MQTT v5 properties set at connect time
  - `payload_format_indicator`, `message_expiry_interval`, `content_type`, `response_topic`, `correlation_data`, and user properties
  - `WillProperties::apply_to_publish_properties()` helper on mqtt5-protocol

- **ACL management helpers** - Runtime ACL rule management
  - `AclManager::list_rules()`, `list_user_rules()`, `remove_rule()`
  - `PasswordAuthProvider::list_users()`

- **`ClientPublishEvent.user_id`** - Publish event now includes the authenticated user identity for event handlers

### Fixed

- **WASM transport Drop impls** - `BroadcastChannelWriter`, `MessagePortWriter`, and `WasmWriter` now properly clean up event handlers and close connections on drop
  - Prevents closure-after-drop panics in WASM environments

- **WASM WebSocket recursive mutex panic** - Replaced `Arc<Mutex<Option<oneshot::Sender>>>` with `Rc<Cell<Option<oneshot::Sender>>>` in WebSocket connect
  - The JS `onopen`/`onerror` callbacks run synchronously on the same thread, making `Mutex` prone to recursive locking

### Changed

- **`disconnect()` returns `Err(NotConnected)` when not connected** - Previously returned `Ok(())`
  - Callers that need the old behavior can match on `Err(MqttError::NotConnected)`

- **`build_will_properties` simplified** - Uses `WillProperties::into()` conversion instead of manual property-by-property construction

## [mqtt5 0.22.0] / [mqtt5-wasm 0.10.2] / [mqttv5-cli 0.20.2] - 2026-01-27

### Added

- **CompositeAuthProvider** - Chains a primary auth provider with a fallback; falls through to fallback on `BadAuthenticationMethod`, enabling mixed enhanced/password auth
- **`MqttBroker::auth_provider()`** - Getter to extract the broker's built auth provider for wrapping with `CompositeAuthProvider`

## [mqtt5-protocol 0.9.4] / [mqtt5 0.21.1] / [mqtt5-wasm 0.10.1] / [mqttv5-cli 0.20.1] - 2026-01-26

### Fixed

- **Invalid packet_id initialization** - `PublishPacket::new` no longer sets packet_id to 0 for QoS > 0 (0 is not a valid MQTT packet identifier)

### Added

- Debug tracing for outgoing PUBLISH packets and retained message delivery

## [mqtt5 0.21.0] / [mqtt5-wasm 0.10.0] / [mqttv5-cli 0.20.0] - 2026-01-21

### Added

- **Change-only delivery** - Broker-configured duplicate payload suppression
  - Only delivers messages when payload differs from last delivered value per topic per subscriber
  - Configured via `ChangeOnlyDeliveryConfig` with topic patterns (e.g., `sensors/#`)
  - Reduces bandwidth for topics that frequently publish unchanged values
  - State persists across client reconnections
  - WASM support: `set_change_only_delivery_enabled`, `add_change_only_delivery_pattern`
  - New example: `change-only-delivery/`

### Changed

- **WASM bridge loop prevention disabled by default** - TTL changed from 60s to 0 (disabled)
  - Prevents unexpected behavior for users who don't need loop prevention
  - Enable explicitly with `set_loop_prevention_ttl_secs(60)` if needed

- Internal dependency management: mqtt5 crate now uses workspace `[patch.crates-io]`

## [mqtt5 0.20.0] / [mqtt5-wasm 0.9.0] / [mqttv5-cli 0.19.0] - 2026-01-19

### Added

- **Codec compression system** for payload compression/decompression
  - `codec-gzip` and `codec-deflate` features for native mqtt5 crate
  - `codec` feature for mqtt5-wasm with gzip and deflate support
  - `CodecRegistry` for managing multiple compression algorithms
  - Automatic compression with configurable minimum payload size threshold
  - CLI flags: `--codec` (gzip/deflate), `--codec-level` (1-9), `--codec-min-size` (bytes)

- **Bridge loop prevention configuration** via wasm-bindgen setters
  - `loop_prevention_ttl_secs` setter on `WasmBridgeConfig`
  - `loop_prevention_cache_size` setter on `WasmBridgeConfig`
  - SHA-256 fingerprinting for duplicate message detection
  - Configurable TTL for fingerprint cache entries

- **WASM examples** for new features
  - `codec-compression/` - Interactive compression demo with gzip/deflate
  - `loop-prevention/` - Bridge loop prevention visualization

### Fixed

- **WASM stack overflow** with miniz_oxide compression
  - Uses miniz_oxide 0.9.0 with box fix for `LZOxide.codes` array
  - Moves 64KB allocation from stack to heap
  - Compression now works with default 1MB WASM stack

### Changed

- Bridge configuration now uses wasm-bindgen setters for JavaScript property access
- WASM broker connection stability improvements

## [mqtt5-protocol 0.9.2] - 2026-01-17

### Fixed

- **Embedded target build**: Updated bebytes to 3.0.2 which fixes `no_std` support
  - Resolves `Vec` not found error when building for `thumbv7em-none-eabihf` and other embedded targets
  - Removed workaround `Vec` imports that are no longer needed

## [mqtt5 0.19.0] - 2026-01-15

### Changed

- **BREAKING: Sync function signatures**: Removed `async` from functions that don't await internally
  - `CallbackManager`: `register`, `register_with_id`, `unregister`, `dispatch`, `callback_count`, `clear`, `restore_callback`
  - `PasswordAuthProvider`: `add_user`, `add_user_with_hash`, `remove_user`, `user_count`, `has_user`, `verify_user_password`
  - `CertificateAuthProvider`: `add_certificate`, `remove_certificate`, `cert_count`, `has_certificate`
  - `AuthRateLimiter`: `check_rate_limit`, `record_attempt`, `cleanup_expired`
  - `BridgeManager`: `add_bridge`, `list_bridges`
  - `DirectClient`: `queue_publish_message`, `setup_publish_acknowledgment`
  - Callers must remove `.await` from these function calls

- **Parameter type changes**: Some functions now take `&str` instead of `String`
  - `CallbackManager::register` and `register_with_id`: `topic_filter: &str`
  - `CertificateAuthProvider::add_certificate`: `fingerprint: &str, username: &str`

- **Disconnect behavior**: `MqttClient::disconnect()` now returns `Ok(())` when not connected
  - Previously returned `Err(MqttError::NotConnected)`
  - Now treats disconnect on disconnected client as a no-op for simpler cleanup code

## [mqtt5 0.18.3] / [mqtt5-wasm 0.8.3] - 2026-01-14

### Added

- **Lifecycle event callbacks for WASM broker**: JavaScript callbacks for broker activity monitoring
  - `on_client_connect(callback)`: Fires when client connects with `{clientId, cleanStart}`
  - `on_client_disconnect(callback)`: Fires when client disconnects with `{clientId, reason, unexpected}`
  - `on_client_publish(callback)`: Fires on publish with `{clientId, topic, qos, retain, payloadSize}`
  - `on_client_subscribe(callback)`: Fires on subscribe with `{clientId, subscriptions: [{topic, qos}]}`
  - `on_client_unsubscribe(callback)`: Fires on unsubscribe with `{clientId, topics}`
  - `on_message_delivered(callback)`: Fires on QoS 1/2 ACK with `{clientId, packetId, qos}`
  - Callbacks dispatched asynchronously via `spawn_local` to prevent blocking packet handling

- **Configurable keepalive timeout**: `KeepaliveConfig` type for fine-tuning keepalive behavior
  - `with_keepalive_config()` and `with_keepalive_timeout_percent()` on `ConnectOptions`
  - Allows longer timeout tolerance for high-latency connections
  - `with_lock_retry()` for configuring PINGREQ lock acquisition behavior

- **Skip bridge forwarding flag**: `ClientHandler::with_skip_bridge_forwarding(true)` for internal connections
  - Messages from flagged connections route to local subscribers only
  - Prevents message loops in distributed broker deployments
  - Replaces client ID naming conventions for internal traffic identification

- **Cluster listener configuration**: `ClusterListenerConfig` for dedicated inter-node communication ports
  - `BrokerConfig::with_cluster_listener()` to configure cluster listener addresses
  - Connections on cluster listeners automatically have bridge forwarding disabled
  - Supports TCP, TCP+TLS, and QUIC transports via `ClusterTransport` enum
  - Use `ClusterListenerConfig::quic()` for QUIC-based cluster communication

### Changed

- **Async callback dispatch**: Message callbacks now dispatched via spawned tasks
  - Prevents reader task from blocking when callbacks are slow
  - Improves connection stability under high message load

- **Priority keepalive mechanism**: Keepalive uses try_lock with retry for shared state access
  - Falls back to spawned task if lock contention detected
  - Ensures keepalive pings are sent even during heavy publish activity

## [mqttv5-cli 0.18.0] - 2026-01-08

### Added

- **Human-readable duration parsing**: All duration CLI flags now accept humantime formats
  - Supports: `30s`, `5m`, `1h`, `1m30s`, `500ms` in addition to raw numbers
  - Applies to: `--timeout`, `--keep-alive`, `--session-expiry`, `--will-delay`, `--delay`, `--interval`
  - Backward compatible: raw numbers interpreted as seconds (except `--interval` which uses milliseconds)

- **`--delay` flag for pub command**: Delay before publishing the first message
  - Example: `mqttv5 pub -t test -m hello --delay 5s`

- **`--repeat` and `--interval` flags for pub command**: Repeated message publishing
  - `--repeat N`: Publish N times (0 = infinite until Ctrl+C)
  - `--interval`: Time between publishes (e.g., `1s`, `500ms`, `2m`)
  - Graceful Ctrl+C handling with publish count summary

- **`--at` flag for pub command**: Scheduled publishing at specific time
  - Time formats: `14:30`, `14:30:00` (today/tomorrow), ISO 8601 (`2025-01-15T14:30:00`)
  - Auto-rolls to tomorrow if time-of-day already passed
  - Conflicts with `--delay` (mutually exclusive)

## [0.18.1] / [mqtt5-wasm 0.8.1] / [mqttv5-cli 0.17.1] - 2026-01-07

### Added

- **`--wait-response` for pub command**: Request-response pattern support in CLI
  - Auto-generates correlation data, subscribes to response topic before publishing
  - `--timeout`, `--response-count`, `--output-format` options
  - JSON pretty-printing and verbose output modes

- **Runtime ACL default permission**: Change default allow/deny at runtime
  - `set_default_permission()` and `get_default_permission()` methods on `AclManager`
  - `set_acl_default_deny()` and `set_acl_default_allow()` in WASM broker

### Fixed

- **WASM client PUBACK/PUBCOMP handling**: QoS 1 and QoS 2 publishes now properly await acknowledgments
- **WASM client SUBACK handling**: Subscribe now awaits SUBACK and checks for rejection
- **QoS 2 PUBREC rejection cleanup**: Session state properly cleaned up when PUBREC indicates failure
- **Human-readable CONNACK messages**: Connection rejections now show descriptive error messages

## [0.18.0] / [mqtt5-protocol 0.9.0] / [mqtt5-wasm 0.8.0] / [mqttv5-cli 0.17.0] - 2026-01-06

### Added

- **Shared bridge types in mqtt5-protocol**: Bridge logic shared between native and WASM
  - `BridgeDirection`, `TopicMappingCore`, `BridgeStats` types
  - `evaluate_forwarding()` function for consistent forwarding decisions
  - Reduces code duplication between mqtt5 and mqtt5-wasm crates

- **Auto-reconnection for WASM client**: Automatic reconnection with exponential backoff
  - `WasmReconnectOptions` for configuring initial delay, max delay, backoff factor, and max attempts
  - `on_reconnecting` and `on_reconnect_failed` callbacks for monitoring reconnection state
  - `set_reconnect_options()` and `enable_auto_reconnect()` methods

- **Failover/backup brokers for WASM client**: Multiple broker URLs for high availability
  - `addBackupUrl()`, `clearBackupUrls()`, `getBackupUrls()` methods on `WasmConnectOptions`
  - Backup URLs tried in order during reconnection when primary fails

- **Hot reload config for WASM broker**: Runtime configuration updates
  - `update_config()` method to apply new broker configuration
  - `on_config_change()` callback with hash-based change detection
  - `get_config_hash()`, `get_max_clients()`, `get_max_packet_size()`, `get_session_expiry_interval_secs()` getters

### Changed

- **Bridge implementation refactored** to use shared types from mqtt5-protocol
  - `TopicMapping` now wraps `TopicMappingCore` from mqtt5-protocol
  - Forwarding logic consolidated in `evaluate_forwarding()` function

## [0.17.2] / [mqttv5-cli 0.16.2] - 2025-12-30

### Added

- **`fallback_tcp` convenience field for bridges**: Simple boolean to fall back to TCP if primary protocol fails
  - Set `fallback_tcp: true` instead of manually adding `Tcp` to `fallback_protocols`
  - TCP is appended to fallback list only if not already present

- **`connection_retries` for bridge connections**: Retry primary protocol before falling back
  - Default: 3 retries with 1 second delay between attempts
  - Only falls back to secondary protocols after all retries exhausted

### Changed

- **Reduced binary size by ~19%**: Optimized crypto backend selection
  - Use only `ring` crypto backend (removed `aws-lc-rs` dual compilation)
  - Enable symbol stripping in release builds
  - Binary reduced from 8.4MB to 6.8MB

## [0.17.1] / [mqttv5-cli 0.16.1] - 2025-12-30

### Added

- **QUIC transport options for bridges**: Fine-grained control over QUIC bridge behavior
  - `quic_stream_strategy`: Control stream usage (`control_only`, `data_per_publish`, `data_per_topic`, `data_per_subscription`)
  - `quic_flow_headers`: Enable/disable flow control headers in QUIC streams
  - `quic_datagrams`: Enable/disable QUIC datagram support for low-latency messaging
  - `quic_max_streams`: Limit concurrent QUIC streams per bridge connection

- **mTLS support for QUIC bridges**: Client certificate authentication over QUIC
  - `ca_cert`, `client_cert`, `client_key` fields work with `quics://` protocol
  - Enables mutual TLS authentication for secure broker-to-broker communication

- **CLI request/response options**: `--response-topic` and `--correlation-data` flags for `mqttv5 pub`
  - Enables MQTT 5.0 request/response messaging patterns from the command line
  - Correlation data accepts hex-encoded bytes

### Fixed

- **CLI mTLS for QUIC**: TLS certificate options (`--ca-cert`, `--cert`, `--key`) now apply to `quics://` URLs
  - Previously only worked with `ssl://` and `mqtts://` schemes

## [0.17.0] - 2025-12-30

### Added

- **QUIC bridge support**: Broker-to-broker bridges can now use QUIC transport
  - New `protocol` field in `BridgeConfig` with options: `tcp`, `tls`, `quic`, `quics`
  - `quic` skips certificate verification (self-signed certs, testing)
  - `quics` verifies certificates (production)
  - Deprecates `use_tls` field in favor of `protocol`

- **MQTT 5.0 request/response support** in `ClientPublishEvent`
  - `response_topic` field exposed for request/response patterns
  - `correlation_data` field exposed for correlating requests with responses
  - Enables server-side request/response handling via broker event hooks

- **Shared error classification** in mqtt5-protocol crate
  - `RecoverableError` enum for categorizing connection errors
  - `MqttError::classify()` method for determining retry behavior
  - Shared between mqtt5 and mqtt5-wasm crates

- **Shared keepalive logic** in mqtt5-protocol crate
  - `KeepaliveConfig` for configurable keepalive timing
  - `calculate_ping_interval()` and `is_keepalive_timeout()` functions
  - Unified keepalive behavior across native and WASM clients

- **Connection state machine** in mqtt5-protocol crate
  - `ConnectionState`, `ConnectionEvent`, `ConnectionStateMachine` types
  - Shared connection lifecycle management across platforms

### Changed

- **ReconnectConfig unified** to use mqtt5-protocol crate
  - Moved reconnection configuration to shared protocol crate
  - Uses integer-only math for no_std compatibility
  - Consistent reconnection behavior across platforms

- **PacketIdGenerator** in mqtt5-wasm now uses mqtt5-protocol implementation
  - Eliminates duplicate packet ID generation logic
  - Ensures consistent packet ID handling across all platforms

## [0.16.3] - 2025-12-27

### Changed

- **Bridge loop prevention**: Downgrade loop detection from `warn!` to `debug!` level
  - Loop blocking in `BridgeDirection::Both` is expected behavior, not a warning condition
  - Use `RUST_LOG=mqtt5::broker::bridge=debug` to see loop detection messages

## [0.16.2] - 2025-12-26

### Fixed

- **Bridge loop prevention**: Rate-limit warnings to one per message fingerprint
  - Previously logged a warning on every duplicate detection (~600/minute for heartbeats)
  - Now logs only on first detection, then suppresses until TTL expires
  - Reduces log spam when `BridgeDirection::Both` causes expected duplicates

## [0.16.1] / [mqtt5-wasm 0.7.1] - 2025-12-26

### Changed

- **mqtt5-wasm**: Fixed all clippy pedantic warnings
  - Added `#[must_use]` annotations to getter methods
  - Added `/// # Errors` documentation to fallible methods
  - Removed `async` from functions that don't await
  - Converted `match` to `if let`/`let...else` patterns where appropriate
  - Fixed format strings to use inline variables

### Added

- **CI**: Added `wasm-clippy` with strict pedantic linting to `ci-verify`
  - Uses `-D warnings -W clippy::pedantic` with `--features broker`
  - Ensures WASM crate maintains code quality standards

## [0.16.0] / [mqtt5-protocol 0.7.0] / [mqtt5-wasm 0.7.0] - 2025-12-22

### Added

- **`no_std` support for mqtt5-protocol** enabling embedded/bare-metal MQTT clients
  - Works on ARM Cortex-M, RISC-V, and ESP32 microcontrollers
  - Full packet encoding/decoding without standard library
  - Session state management (flow control, message queues, subscriptions)
  - Topic validation and matching
  - Platform-agnostic time types (Duration, Instant, SystemTime)

- **Embedded time provider** for `no_std` environments
  - `set_time_source(monotonic_millis, epoch_millis)` - initialize time sources
  - `update_monotonic_time(millis)` - update monotonic clock from hardware timer
  - `update_epoch_time(millis)` - update wall clock if available
  - Uses `AtomicU32` pairs for 32-bit target compatibility

- **Embedded single-core feature** (`embedded-single-core`)
  - Enables `portable-atomic/unsafe-assume-single-core` for more efficient atomics
  - Use on single-core MCUs like ESP32-C3, STM32F4

- **CI embedded target verification**
  - `thumbv7em-none-eabihf` (ARM Cortex-M4F)
  - `riscv32imac-unknown-none-elf` (RISC-V with atomics)
  - `riscv32imc-unknown-none-elf` (RISC-V single-core)

### Changed

- **Session module refactored** to mqtt5-protocol for embedded reuse
  - `FlowControlConfig`, `FlowControlState` moved from mqtt5
  - `SessionLimits`, `MessageQueue`, `SubscriptionManager` moved from mqtt5
  - mqtt5 crate re-exports for backwards compatibility

- **Dependencies updated** for `no_std` compatibility
  - `portable-atomic` for cross-platform atomics
  - `portable-atomic-util` for Arc without std
  - `hashbrown` for HashMap/HashSet without std
  - `bytes` with `extra-platforms` feature

### Fixed

- **Packet ID generator** no longer has potential infinite loop under contention
  - Added retry limit with `fetch_add` fallback
- **MAX_BINARY_LENGTH** corrected from 65536 to 65535 per MQTT spec
- **MqttString::create()** now validates null characters per MQTT spec
- **Code quality** - replaced `#[allow(clippy::must_use_candidate)]` with `#[must_use]`

## [0.15.2] / [mqtt5-protocol 0.6.1] / [mqtt5-wasm 0.6.2] - 2025-12-20

### Changed

- Update bebytes dependency to 3.0

## [0.15.1] / [mqtt5-wasm 0.6.1] - 2025-12-20

### Added

- `WasmBroker.start_sys_topics()` for $SYS topic publishing in WASM broker
- `WasmBroker.stop_sys_topics()` to stop the $SYS publisher
- Made `SysTopicsProvider` publish methods public for reuse

### Fixed

- WASM build warnings for unused fields (`acl_file`, `password_file`, `cert_file`)

## [0.15.0] / [mqtt5-protocol 0.6.0] / [mqtt5-wasm 0.6.0] - 2025-12-19

### Performance

- **Throughput: 180k → 540k msg/s** (3x improvement)
  - RwLock→Mutex for client writer, write buffer reuse, batch message processing, rate limit fast path
- **Zero-allocation PUBLISH encoding** - direct buffer writes, no intermediate Vec
- **Read buffer reuse** - stack-allocated header, reusable payload buffer
- **Write-behind session caching** for file storage (2.6k → 10k conn/s)
- **Memory: 1.5MB → 155KB per connection** - reduced channel buffer capacity

### Added

- Benchmark modes: `connections`, `latency`
- Benchmark options: `--storage-backend`, `--filter`

### Fixed

- **QUIC datagram receiving** - broker now processes incoming QUIC datagrams
  - Added `datagram_receive_buffer_size` configuration to enable datagram reception
  - Added datagram reader loop to decode and route MQTT packets received via datagrams
  - Enables ultra-low-latency QoS 0 PUBLISH via `--quic-datagrams` flag

### Changed

- Consolidated transport configuration
- Increased default `max_connections_per_ip`
- **Code quality**: removed clippy allows, added `#[must_use]`, fixed unsafe cast, removed dead code

## [0.14.0] / [mqtt5-protocol 0.5.0] / [mqtt5-wasm 0.5.0] - 2025-12-18

### Added

- **Authentication rate limiting** protects against brute-force attacks
  - Configurable via `RateLimitConfig` in `AuthConfig`
  - Default: 5 attempts per 60 seconds, 5-minute lockout
  - IP-based tracking with automatic cleanup

- **Federated JWT authentication** with RBAC integration
  - Multi-issuer support with automatic JWKS key refresh
  - Three auth modes: `IdentityOnly`, `ClaimBinding`, `TrustedRoles`
  - Session-scoped roles option for enhanced security
  - Role mappings from JWT claims to broker roles

### Changed

- **JWKS HTTP client** now uses hyper instead of manual HTTP parsing
  - Proper HTTP/1.1 compliance with automatic chunked encoding handling
  - Better TLS validation via hyper-rustls

### Security

- **JWT sub claim validation** prevents namespace injection attacks
  - Rejects sub claims containing `:` character
  - Rejects control characters
  - Enforces 256-character maximum length

## [0.13.0] / [mqtt5-protocol 0.4.0] / [mqtt5-wasm 0.4.0] - 2025-12-11

### Fixed

- **Retained message delivery** now always sets retain flag to true
  - Previously incorrectly cleared retain flag based on `retain_as_published` option
  - `retain_as_published` only affects normal message routing, not retained message delivery to new subscribers

- **Max QoS validation** on incoming PUBLISH packets
  - Broker now rejects PUBLISH messages that exceed advertised `maximum_qos`
  - Returns `QoSNotSupported` reason code in PUBACK/PUBREC

- **retain_handling** now passed during session restore
  - Previously lost when client reconnected with `clean_start=false`

### Changed

- **`with_credentials()` password parameter** changed from `impl Into<Vec<u8>>` to `impl AsRef<[u8]>`
  - Enables cleaner API: `.with_credentials("user", "password")` instead of `.with_credentials("user", b"password")`
  - Accepts `&str`, `&[u8]`, `Vec<u8>`, and byte literals

- **Broker config duration fields** now use human-readable format via `humantime_serde`
  - `session_expiry_interval`, `server_keep_alive`, `cleanup_interval`
  - Example: `session_expiry_interval = "1h"` instead of `{ secs = 3600, nanos = 0 }`

- **WASM broker `allow_anonymous`** now defaults to `false`
  - Configure via `WasmBrokerConfig.allow_anonymous = true` to allow anonymous connections
  - Aligns with secure-by-default approach used in native broker

### Added

- **WASM broker ACL support**
  - `add_acl_rule(username, topic_pattern, permission)` - permission: "read", "write", "readwrite", "deny"
  - `clear_acl_rules()` - remove all ACL rules
  - `acl_rule_count()` - get number of configured rules
  - Uses `AclManager::allow_all()` by default (all authenticated users have full access)

- **Auth Tools example** (`examples/auth-tools/`)
  - Browser-based password hash generator using same Argon2 algorithm as CLI
  - ACL rule builder with topic wildcard support
  - Copy or download generated files for use with native broker

## [0.12.0] / [mqtt5-protocol 0.3.0] / [mqtt5-wasm 0.3.0] - 2025-12-07

### Fixed

- **WASM WebSocket** now sends `mqtt` subprotocol per spec [MQTT-6.0.0-3]
- **QUIC stream frame transmission race condition** in `send_packet_on_stream()`
  - Added `tokio::task::yield_now()` after `SendStream::finish()` to allow QUIC I/O driver to transmit frames
  - Fixes issue where rapid sequential publishes could queue streams faster than transmission, causing data loss on disconnect

### Changed

- **Secure-first CLI authentication UX** following Mosquitto 2.0+/EMQX 5.0+ patterns
  - `--allow-anonymous` no longer defaults to true
  - Password file provided without flag → anonymous defaults to false (secure)
  - Non-interactive mode without auth config → clear error with options
  - Interactive mode without auth config → prompts user for decision
  - Explicit `--allow-anonymous` flag works as before
- ACK packet macro refactored to eliminate duplication using helper macros
- bebytes updated from 2.10 to 2.11

### Added

- **MQTT v3.1.1 protocol support** for client, broker, and CLI
  - Full backwards compatibility with MQTT v3.1.1 brokers and clients
  - CLI `--protocol-version` flag accepts `3.1.1`, `v3.1.1`, `4`, `5.0`, `v5.0`, or `5`
  - Broker accepts both v3.1.1 and v5.0 clients simultaneously
  - WASM client supports `protocolVersion` option (4 for v3.1.1, 5 for v5.0)

- **Cross-protocol interoperability** between v3.1.1 and v5.0 clients
  - v3.1.1 clients can publish to v5.0 subscribers and vice versa
  - Messages encoded with subscriber's protocol version (not publisher's)
  - Subscription stores subscriber's protocol version for correct message delivery

- **WASM callback properties** for MQTT5 request-response patterns
  - JavaScript callbacks now receive `(topic, payload, properties)` instead of `(topic, payload)`
  - `WasmMessageProperties` struct exposes: `responseTopic`, `correlationData`, `contentType`, `payloadFormatIndicator`, `messageExpiryInterval`, `subscriptionIdentifiers`, `getUserProperties()`
  - Enables request-response patterns with correlation data echo and dynamic response topics

## [0.11.4] / [mqtt5-protocol 0.2.1] - 2025-12-04

### Fixed

- **QUIC data stream byte consumption bug** in broker's QUIC acceptor
  - `try_read_flow_header()` was consuming bytes when checking for flow headers but not returning them when they weren't flow headers
  - This caused QUIC stream strategies (DataPerPublish, DataPerTopic, DataPerSubscription) to fail with "Malformed packet" errors
  - Added `FlowHeaderResult` with `leftover` field to preserve non-flow-header bytes
  - Added `read_packet_with_buffer()` to use leftover bytes before reading from stream

### Added

- **MQTT v5.0 implementation gaps** addressed
  - Bridge failover with exponential backoff reconnection
  - Quota management for publish rate limiting
  - Receive maximum enforcement in client

## [0.11.3] / [mqtt5-wasm 0.2.4] - 2025-12-03

### Fixed

- **Subscription options now persist across session restore** (both brokers)
  - Added `StoredSubscription` struct to store full MQTT5 subscription options
  - `no_local`, `retain_as_published`, `retain_handling`, and `subscription_id` now preserved
  - Previously hardcoded to defaults on reconnect with `clean_start=false`

- **WASM broker subscription_id** now passed to router during subscribe
  - Was stored in session but not registered with router

- **WASM broker retain_as_published** handling for retained messages
  - Now respects the flag instead of always setting `retain=true`

### Added

- **Integration tests** for subscription options persistence across reconnection

## [mqtt5-wasm 0.2.3] - 2025-12-01

### Fixed

- **WASM broker keep-alive timeout** now properly triggers will message publication
  - Fixed blocked packet read preventing keep-alive detection
  - Uses channel-based signaling to interrupt async reads on timeout

### Added

- **Will message example** demonstrating MQTT Last Will and Testament feature
  - In-tab broker with two clients (observer + device with will)
  - 5-second keep-alive with countdown timer UI
  - Force disconnect button to trigger will message

## [0.11.2] - 2025-11-29

### Changed

- Bump mqtt5-protocol to 0.2.0 to include MQoQ reason codes

## [0.11.1] - 2025-11-28

### Fixed

- **Bridge message loop prevention** for bidirectional bridges
  - Added `route_message_local_only()` method to MessageRouter
  - Native bridge connections now use local-only routing for incoming messages
  - WASM bridge connections updated to prevent message echo loops
  - Prevents infinite loops when bridges forward messages back and forth

- **WASM bridge `no_local` subscription support**
  - Bridge subscriptions now use `no_local=true` to prevent receiving own messages
  - Added `subscribe_with_callback_internal_opts()` for internal bridge use
  - Fixes client echo issue in bidirectional WASM broker bridges

### Added

- **WASM broker-bridge example** with comprehensive documentation
  - Two-broker bidirectional bridge demonstration
  - Visual diagram of bridge architecture
  - Explanation of `no_local` flag importance for bridges
  - Debug logging panel for message flow tracing

- **Broker readiness signal** via `ready_receiver()` method
  - Returns a `watch::Receiver<bool>` that signals when broker is accepting connections
  - Eliminates need for arbitrary sleep delays in tests and applications
  - Used throughout bridge tests for reliable startup synchronization

### Changed

- Cargo.toml keyword changed from "iot" to "client" for crates.io

## [0.11.0] - 2025-11-26

### Added

- **mqtt5-wasm npm package** published at version 0.1.2
  - Available via `npm install mqtt5-wasm`
  - Fixed README with correct installation instructions for both npm and Cargo
  - Package available at https://www.npmjs.com/package/mqtt5-wasm

- **WASM broker bridging** for connecting in-browser brokers via MessagePort
  - `WasmBridgeConfig` for bridge name, client settings, topic mappings
  - `WasmTopicMapping` with pattern, direction (In/Out/Both), QoS, prefixes
  - `add_bridge(config, port)` / `remove_bridge(name)` broker methods
  - Bidirectional message forwarding between brokers

- **Tracing instrumentation** for transport layer
  - `#[instrument]` attributes on transport connect/read/write operations
  - Structured logging for connection lifecycle events
  - Debug-level tracing for packet I/O operations

- **QUIC transport support** for MQTT over QUIC (RFC 9000)
  - QUIC URL scheme: `quic://host:port` (default port 14567)
  - Built-in TLS 1.3 encryption (QUIC mandates encryption)
  - Certificate verification with configurable CA certificates
  - Server name indication (SNI) support
  - ALPN protocol negotiation (`mqtt`)

- **QUIC multistream architecture** for parallel MQTT operations
  - Eliminates head-of-line blocking for concurrent publishes
  - Stream strategies: `ControlOnly`, `DataPerPublish`, `DataPerTopic`, `DataPerSubscription`
  - Configurable stream management with `QuicStreamManager`
  - Automatic stream lifecycle management

- **Flow headers for stream state recovery**
  - `FlowId` - Unique identifier for stream state tracking (client/server initiated)
  - `FlowFlags` - Recovery mode, persistent QoS, subscription state flags
  - `DataFlowHeader` - Stream initialization with expire intervals
  - `FlowRegistry` - Server-side flow state management
  - bebytes-based bit field serialization for compact encoding

- **QUIC client configuration**
  - `QuicClientConfig` builder pattern for connection setup
  - Insecure mode for development/testing
  - CA certificate loading from file or PEM bytes
  - Custom server name verification

- **Receive-side multistream support**
  - Background stream acceptor for server-initiated streams
  - Packet routing from multiple concurrent streams
  - Stream-aware packet decoding with flow context

### Technical Details

- **Transport layer**: Quinn 0.11 for QUIC implementation
- **Crypto provider**: Ring for TLS operations
- **Stream management**: Async stream multiplexing with tokio
- **Flow encoding**: bebytes derive macros for zero-copy serialization
- **Test coverage**: 20 multistream integration tests, unit tests for all components

### Compatibility

- EMQX 5.0+ (native MQTT-over-QUIC support)
- Standard QUIC servers supporting ALPN `mqtt`

## [0.10.0] - 2025-11-24

### BREAKING CHANGES

- **Workspace restructuring**: Project reorganized into proper Rust workspace with three crates
  - **mqtt5-protocol**: Platform-agnostic MQTT v5.0 core (packets, types, Transport trait)
  - **mqtt5**: Native client and broker for Linux, macOS, Windows
  - **mqtt5-wasm**: WebAssembly client and broker for browsers
  - Library moved to `crates/mqtt5/` directory
  - CLI remains in `crates/mqttv5-cli/` as sister project
  - Import paths unchanged for native: `use mqtt5::*` still works
  - WASM now uses: `use mqtt5_wasm::*` and imports from `./pkg/mqtt5_wasm.js`
  - Example paths:
    - Native examples: `crates/mqtt5/examples/`
    - WASM examples: `crates/mqtt5-wasm/examples/`
  - Cargo commands now require `-p` flag: `cargo run -p mqtt5 --example simple_broker`
  - Test certificate paths remain at workspace root: `test_certs/`
  - Git history preserved: all files tracked as renames

### Added

- Broker support for Request Response Information property
- Broker support for Request Problem Information property
- Conditional reason strings in error responses based on client preference
- CLI `--response-information` flag for broker command
- CLI subscribe command: `--retain-handling` and `--retain-as-published` options
- CLI publish command: `--message-expiry-interval` and `--topic-alias` options
- Storage version checking with clear error messages for incompatible formats
  - Automatically creates `.storage_version` file in storage directory
  - Detects version mismatches and provides migration instructions
  - Prevents silent data corruption from format changes

- **mqtt5-protocol crate**: Platform-agnostic MQTT v5.0 core extracted from mqtt5

  - Packet encoding/decoding for all MQTT v5.0 packet types
  - Protocol types (QoS, properties, reason codes)
  - Error types (`MqttError`, `Result`)
  - Topic matching and validation
  - Transport trait for platform-agnostic I/O
  - Minimal dependencies: `bebytes`, `bytes`, `serde`, `thiserror`, `tracing`
  - Shared by both mqtt5 (native) and mqtt5-wasm (browser) crates

- **mqtt5-wasm crate**: Dedicated WebAssembly crate for browser environments

  - Full MQTT v5.0 protocol support compiled to WebAssembly
  - Three connection modes:
    - `connect(url)` - WebSocket connection to external MQTT brokers
    - `connect_message_port(port)` - Direct connection to in-tab broker
    - `connect_broadcast_channel(name)` - Cross-tab messaging via BroadcastChannel API
  - **QoS 0 support**: `publish(topic, payload)` for fire-and-forget messaging
  - **QoS 1 support**: `publish_qos1(topic, payload, callback)` with PUBACK acknowledgment
  - **QoS 2 support**: `publish_qos2(topic, payload, callback)` with full four-way handshake
    - PUBLISH → PUBREC → PUBREL → PUBCOMP flow
    - 10-second timeout for incomplete flows
    - Duplicate detection with 30-second tracking window
    - Status tracking for each QoS 2 message
  - **Subscription management**:
    - `subscribe(topic)` - Subscribe without callback
    - `subscribe_with_callback(topic, callback)` - Subscribe with message handler
    - `unsubscribe(topic)` - Remove subscriptions dynamically
  - **Connection event callbacks**:
    - `on_connect(callback)` - Receive CONNACK with reason code and session_present flag
    - `on_disconnect(callback)` - Notified when connection closes
    - `on_error(callback)` - Error notifications including keepalive timeouts
  - **Automatic keepalive**:
    - Sends PINGREQ every 30 seconds automatically
    - Detects connection timeout after 90 seconds
    - Triggers error and disconnect callbacks on timeout
  - **Connection state management**: `is_connected()`, `disconnect()`

- **WASM broker implementation** for in-browser MQTT broker

  - `WasmBroker` - Complete MQTT broker running in browser tab
  - `create_client_port()` - Create MessagePort for client connections
  - Memory-only storage backend (no file I/O in browser)
  - AllowAllAuthProvider for development/testing
  - Full MQTT v5.0 feature support (QoS, retained messages, subscriptions)
  - Perfect for testing, demos, and offline-capable applications

- **WASM transport layer** with async bridge patterns

  - **WebSocket transport**: `WasmWebSocketTransport` using web_sys::WebSocket
  - **MessagePort transport**: Channel-based IPC for in-tab broker communication
  - **BroadcastChannel transport**: Cross-tab messaging for distributed applications
  - Async bridge converting Rust futures to JavaScript Promises
  - Split reader/writer pattern for concurrent packet I/O

- **Platform-gated dependencies** for WASM compatibility

  - Native CLI dependencies (clap, tokio) excluded from WASM builds
  - Conditional compilation for WASM vs native targets
  - Time module abstraction (std::time vs web_sys::window)
  - Single codebase supporting native and WASM targets

- **WASM examples** demonstrating browser usage in `crates/mqtt5-wasm/examples/`
  - `websocket/` - Connect to external MQTT brokers
  - `qos2/` - QoS 2 flow testing with status visualization
  - `local-broker/` - In-tab broker demonstration
  - Complete browser applications with HTML/JavaScript/CSS
  - Build infrastructure with `wasm-pack` and `build.sh` script

### Enhanced

- BDD test infrastructure updated for workspace structure

  - Dynamic workspace root discovery
  - CLI binary path resolution using CARGO_BIN_EXE environment variable
  - TLS certificate paths computed from workspace root
  - All 30 BDD scenarios passing (140 steps)

- Documentation updated for three-crate architecture
  - ARCHITECTURE.md now documents crate organization and dependencies
  - README.md explains mqtt5-protocol, mqtt5, and mqtt5-wasm separation
  - Cargo commands include `-p` flag for workspace navigation
  - Example paths updated: `crates/mqtt5/examples/` and `crates/mqtt5-wasm/examples/`
  - GitHub Actions workflows updated for new structure
  - Test certificate paths fixed from package-relative to workspace-relative (`../../test_certs/`)
  - Doctests updated to use correct module paths (`mqtt5_protocol::`, `std::time::Duration`)

### Technical Details

- **Crate Organization**:
  - mqtt5-protocol: Platform-agnostic core with minimal dependencies
  - mqtt5: Native implementation depends on mqtt5-protocol
  - mqtt5-wasm: Browser implementation depends on mqtt5-protocol
  - Transport trait abstraction enables platform-specific I/O implementations
  - Consistent MQTT v5.0 compliance across all platforms
- **WASM Architecture**: Single-threaded using Rc<RefCell<T>> instead of Arc<Mutex<T>>
- **WASM Background Tasks**: Using spawn_local (JavaScript event loop) instead of tokio::spawn
- **WASM Packet Encoding**: Full MQTT v5.0 codec running in browser
- **WASM Limitations**: No TLS socket control (use wss://), no file I/O, no raw sockets
- **Workspace Benefits**: Shared metadata, cleaner structure, better IDE support

### Fixed

- Broker now correctly clears retain flag when delivering retained messages to subscribers with `retain_as_published=false`

## [0.9.0] - 2025-11-12

### Added

- **OpenTelemetry distributed tracing support** (behind `opentelemetry` feature flag)
  - W3C trace context propagation via MQTT user properties (`traceparent`, `tracestate`)
  - automatic span creation for broker publish operations
  - automatic span creation for subscriber message reception
  - bridge trace context forwarding to maintain traces across broker boundaries
  - `TelemetryConfig` for OpenTelemetry initialization configuration
  - `BrokerConfig::with_opentelemetry()` method to enable tracing
- new example: `broker_with_opentelemetry.rs` demonstrating distributed tracing setup
- trace context extraction and injection utilities in `telemetry::propagation` module
- `From<MessageProperties> for PublishProperties` conversion for property forwarding

### Enhanced

- bridge connections now forward all MQTT v5 user properties including trace context
- subscriber callbacks receive complete trace context for distributed observability
- client publish operations automatically inject trace context when telemetry is enabled

## [0.8.0] - 2025-11-09

### Added

- subscription identifier CLI support (`--subscription-identifier` flag)
- ACL CLI command (`mqttv5 acl`) for managing ACL files
- authorization debug logging for troubleshooting ACL issues
- `ComprehensiveAuthProvider::with_providers()` constructor for custom auth providers

### Fixed

- **MQTT v5.0 compliance**: client now validates PUBACK/PUBREC/PUBCOMP reason codes
  - returns `MqttError::PublishFailed(reason_code)` when broker rejects publish
  - properly handles ACL authorization failures (NotAuthorized 0x87)
  - fixes issue where client reported success despite broker rejecting publish
- shared subscription callback matching by stripping share prefix during dispatch

## [0.7.0] - 2025-11-05

### Added

- bridge TLS/mTLS support with CA certificates and client certificates
- bridge exponential backoff reconnection (5s → 10s → 20s → 300s max)
- bridge `try_private` option for Mosquitto compatibility
- comprehensive CLI usage guide (CLI_USAGE.md) with full configuration reference

### Changed

- minimum supported Rust version (MSRV) updated to 1.83

### Fixed

- $SYS topic wildcard matching to prevent bridge message loops
- $SYS topic loop warnings in broker logs

## [0.6.0] - 2025-01-25

### Added

- no local subscription option support
- `--no-local` flag to subscribe command

## [0.5.0] - 2025-01-24

### Added

- improved cargo-make workflow with help command
- comprehensive CLI testing suite
- session management options
- will message support for pub and sub commands

### Changed

- updated tokio-tungstenite to 0.28
- updated dialoguer to 0.12

### Fixed

- MaximumQoS property handling per MQTT v5.0 spec
- will message testing timeouts
- repository cleanup and gitignore configuration

## [0.4.1] - 2025-08-05

### Fixed

- **Reduced CLI verbosity** - Changed default log level from WARN to ERROR
- **Fixed logging levels** - Normal operations no longer logged as errors/warnings
  - Task lifecycle messages (starting/exiting) changed from error/warn to debug
  - Connection and DNS resolution messages changed from warn to debug
  - Reconnection monitoring messages changed from warn to info
  - Server disconnect changed from error to info

## [0.4.0] - 2025-08-04

### Added

- **Unified mqttv5 CLI Tool** - Complete MQTT CLI implementation
  - Single binary with pub, sub, and broker subcommands
  - Superior user experience with smart prompting for missing arguments
  - Input validation with helpful error messages and corrections
  - Both long and short flags for improved ergonomics
  - Complete self-reliance - no external MQTT tools needed
- **Complete MQTT v5.0 Broker Implementation**
  - Production-ready broker with full MQTT v5.0 compliance
  - Multi-transport support: TCP, TLS, WebSocket in single binary
  - Built-in authentication: Username/password, file-based, bcrypt
  - Access Control Lists (ACL) for fine-grained topic permissions
  - Broker-to-broker bridging with loop prevention
  - Resource monitoring with connection limits and rate limiting
  - Session persistence and retained message storage
  - Shared subscriptions for load balancing
  - Hot configuration reload without restart
- **Advanced Connection Retry System**
  - Smart error classification distinguishing recoverable from non-recoverable errors
  - AWS IoT-specific error handling (RST, connection limit detection)
  - Exponential backoff with configurable retry policies
  - Different retry strategies for different error types

### Changed

- **Platform Transformation**: Project evolved from client library to complete MQTT v5.0 platform
- **Unified CLI**: All documentation and examples now use mqttv5 CLI
- **Comprehensive Documentation Overhaul**:
  - Restructured docs/ with separate client/ and broker/ sections
  - Added complete broker configuration reference
  - Added authentication and security guides
  - Added deployment and monitoring documentation
  - Updated all examples to show dual-platform usage
- **Development Workflow**: Standardized on cargo-make for consistent CI/build commands
- **Architecture**: Maintained NO EVENT LOOPS principle throughout broker implementation

### Removed

- Unimplemented AuthMethod::External references from documentation

## [0.2.0] - 2025-07-30

### Added

- **Complete MQTT v5.0 protocol implementation** with full compliance
- **BeBytes 2.6.0 integration** for high-performance zero-copy serialization
- **Comprehensive async/await API** with no event loops (pure Rust async patterns)
- **Advanced security features**:
  - TLS/SSL support with certificate validation
  - Mutual TLS (mTLS) authentication support
  - Custom CA certificate support for enterprise environments
- **Production-ready connection management**:
  - Automatic reconnection with exponential backoff
  - Session persistence (clean_start=false support)
  - Client-side message queuing for offline scenarios
  - Flow control respecting broker receive maximum limits
- **Focused library examples**:
  - Simple client and broker examples demonstrating core API
  - Transport examples (TCP, TLS, WebSocket) showing configuration patterns
  - Shared subscription and bridging examples for advanced features
- **Testing infrastructure**:
  - Mock client trait for unit testing
  - Property-based testing with Proptest
  - Integration tests with real MQTT broker
  - Comprehensive benchmark suite
- **Advanced tracing and debugging**:
  - Structured logging with tracing integration
  - Comprehensive instrumentation throughout the codebase
  - Performance monitoring capabilities
- **Developer experience**:
  - AWS IoT SDK compatible API (subscribe returns packet_id + QoS)
  - Callback-based message routing
  - Zero-configuration for common use cases
  - Extensive documentation and examples

### Technical Highlights

- **Zero-copy message handling** using BeBytes derive macros
- **Direct async methods** instead of event loops or actor patterns
- **Comprehensive error handling** with proper error types
- **Thread-safe design** with Arc/RwLock patterns
- **Memory efficient** with bounded queues and cleanup tasks
- **Production tested** with extensive integration test suite

### Performance

- High-throughput message processing with BeBytes serialization
- Efficient memory usage with zero-copy patterns
- Concurrent connection handling
- Optimized packet parsing and generation

### Dependencies

- `bebytes ^2.6.0` - Core serialization framework
- `tokio ^1.46` - Async runtime
- `rustls ^0.23` - TLS implementation
- `bytes ^1.10` - Efficient byte handling
- `thiserror ^2.0` - Error handling
- `tracing ^0.1` - Structured logging

### Examples

Eight focused examples demonstrating library capabilities:

1. **simple_client** - Basic client API usage with callbacks and publishing
2. **simple_broker** - Minimal broker setup and configuration
3. **broker_with_tls** - Secure TLS/SSL transport configuration
4. **broker_with_websocket** - WebSocket transport for browser clients
5. **broker_all_transports** - Multi-transport broker (TCP/TLS/WebSocket)
6. **broker_bridge_demo** - Broker-to-broker bridging configuration
7. **broker_with_monitoring** - $SYS topics and resource monitoring
8. **shared_subscription_demo** - Load balancing with shared subscriptions

## [0.3.0] - 2025-08-01

### Added

- **Certificate loading from bytes**: Load TLS certificates from memory (PEM/DER formats)
  - `load_client_cert_pem_bytes()` - Load client certificates from PEM byte arrays
  - `load_client_key_pem_bytes()` - Load private keys from PEM byte arrays
  - `load_ca_cert_pem_bytes()` - Load CA certificates from PEM byte arrays
  - `load_client_cert_der_bytes()` - Load client certificates from DER byte arrays
  - `load_client_key_der_bytes()` - Load private keys from DER byte arrays
  - `load_ca_cert_der_bytes()` - Load CA certificates from DER byte arrays
- **WebSocket transport support**: Full MQTT over WebSocket implementation
  - WebSocket (ws://) and secure WebSocket (wss://) URL support
  - TLS integration for secure WebSocket connections
  - Custom headers and subprotocol negotiation
  - Client certificate authentication over WebSocket
  - Comprehensive configuration options
- **Property-based testing**: Comprehensive test coverage with Proptest
  - 29 new property-based tests covering edge cases and failure modes
  - Certificate loading robustness testing with arbitrary inputs
  - WebSocket configuration validation across all input domains
  - Memory safety verification for all certificate operations
- **AWS IoT namespace validator**: Topic validation for AWS IoT Core
  - Enforces AWS IoT topic restrictions and length limits (256 chars)
  - Device-specific topic isolation
  - Reserved topic protection
- **Supply chain security**: Enhanced security measures
  - GPG commit signing setup
  - Dependabot configuration
  - Security policy documentation

### Fixed

- Topic validation now correctly follows MQTT v5.0 specification
- AWS IoT namespace uses correct "things" (plural) path
- Subscription management handles duplicate topics correctly (replacement behavior)
- All clippy warnings resolved (65+ uninlined format strings)

### Enhanced

- TLS configuration now supports loading certificates from memory for cloud deployments
- WebSocket configuration supports all TLS features (client auth, custom CA, etc.)
- Comprehensive examples showing certificate loading patterns for different deployment scenarios
- CI pipeline optimized and all tests passing

### Use Cases Enabled

- **Cloud deployments**: Load certificates from Kubernetes secrets, environment variables
- **Browser applications**: MQTT over WebSocket for web-based IoT dashboards
- **Firewall-restricted environments**: WebSocket transport bypasses TCP restrictions
- **Secret management integration**: Load certificates from Vault, AWS Secrets Manager, etc.

---

**Note**: This project was originally created as a showcase for the BeBytes derive macro capabilities,
demonstrating serialization in real-world MQTT applications. It has evolved into
a full-featured MQTT v5.0 platform with both client and broker implementations,
complete with a unified CLI tool.
