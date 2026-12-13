# ModernHome for Pumpkin

A Pumpkin Wasm port of [AdvancedHome](https://github.com/Rennex07/AdvancedHome). It provides home management through commands and inventory screens.

## Build

ModernHome targets [Pumpkin 0.3.0](https://github.com/Pumpkin-MC/Pumpkin/releases/tag/0.3.0%2B26.4-26.70) with the v0.2 plugin API and WASIp3. The build pins the SDK to that release commit.

```sh
cargo test
cargo build --locked --offline --release --target wasm32-wasip3
```

Install `target/wasm32-wasip3/release/pumpkin_home.wasm` in the server's plugin directory.

Use the Rust 1.100.0 toolchain pinned in `rust-toolchain.toml` and fetch dependencies
with `cargo fetch --locked` before an offline build.

The homes list updates the open inventory when you change pages or set a home. The default menu shows page numbers in the navigation items.

### The SQLite backend

The SQLite backend is a Cargo feature, because SQLite is compiled from C and that
needs a C compiler for the target:

```sh
cargo build --locked --offline --release --target wasm32-wasip3 --features sqlite
```

For a wasm target that compiler is the [wasi-sdk](https://github.com/WebAssembly/wasi-sdk)
clang, and `cc` has to be told where it is:

```sh
export CC_wasm32_wasip3="$WASI_SDK/bin/wasm32-wasip3-clang"
export AR_wasm32_wasip3="$WASI_SDK/bin/llvm-ar"
cargo build --locked --offline --release --target wasm32-wasip3 --features sqlite
```

Without this feature, selecting SQLite fails to load rather than falling back to JSON.
Use `--features sqlite` with the default build to include all storage backends.

### MySQL and MariaDB (experimental)

The default build includes this backend. Set `storage: mysql` or `storage: mariadb`
in `database.yml`. Build with `--no-default-features` for a JSON-only plugin
that does not request network access. Both names use the `mysql` configuration section.
Create the database and a dedicated account first; the plugin creates its table.
Existing tables must use InnoDB. The connection enables strict SQL writes so
oversized values fail instead of being silently truncated.
The host must grant `network.tcp.connect` and `network.dns`.

The client supports `mysql_native_password` and the cached fast path of
`caching_sha2_password`. Full SHA2 authentication, native TLS and other
authentication plugins are not implemented. Queries and results are unencrypted;
use a trusted network or an authenticated TLS tunnel. A server requiring
unsupported authentication is refused, not downgraded.

MariaDB 11.8.3 persistence and rollback have been exercised through WASIp3 in
Wasmtime 50. Native integration tests also cover oversized writes and rejection
of non-transactional tables. On Pumpkin 0.3.0 with MariaDB 11.8.3, the plugin
connects, creates its table and loads existing homes, and refuses to load when
the login fails. Saving from in-game actions and MySQL itself remain
unverified, so this backend stays experimental.

Database writes are synchronous and serialized with home-state access. A slow
database can delay callbacks; five-second socket timeouts are per I/O operation,
not a deadline for the whole save.

When upgrading from PumpkinHome, stop the server and copy `plugins/data/pumpkinhome` to `plugins/data/ModernHome`. Update any plugin permission override to `ModernHome`.

## Usage

- `/home` opens the homes screen; `/home <number|name>` teleports to one of your homes (names are case-insensitive). `/homes` and `/h` are aliases. `/sethome` saves a home; `/delhome <number>` deletes one.
- `/ahome reload`, `/ahome help`, `/ahome see <player>` and `/ahome osee <name-or-uuid>` are administrative commands. `see` requires an online player. `osee` can open homes of previously observed players by their last known name, or existing home owners by UUID. Ambiguous names require UUIDs. For players seen before installation, copy Pumpkin's server data/usercache.json into the ModernHome plugin data directory and restart. The optional import adds historical UUID/name pairs without replacing newer observed names; home records are not migrated. The name index is local to the server.
- `/ahome import <json|mysql|mariadb|sqlite>` copies homes from another configured backend, skipping existing player and home number pairs. SQL sources must be included in the build. Import does not apply per-player home limits, so an imported player may end up above theirs.
- `ModernHome:home` allows home commands and defaults to allowed.
- `ModernHome:admin` allows `/ahome`, administrative actions, unlimited homes and instant teleports. It defaults to operator level 2; ordinary players are not shown `/ahome` in Pumpkin's command tree. Explicit permission denials are respected.
- `ModernHome:cooldown.bypass` bypasses the home teleport cooldown and defaults to operator level 2.
- `ModernHome:limit.N` sets a home limit, for example `ModernHome:limit.10`. The largest granted N wins, up to `home-limit-scan-max` in the configuration. Non-admins without a limit grant get one home.
- Permission names are case-sensitive. Replace legacy `home.admin` grants with `ModernHome:admin` and `advancedhomes.limit.N` grants with `ModernHome:limit.N`. The former `ModernHome:ahome` root grant is replaced by `ModernHome:admin`.
- `teleport-cooldown` in `config.yml` sets the time between home teleports in seconds (default `0`, disabled). The existing `teleport-time` controls the teleport countdown.
- Messages, GUI layouts and sounds are configurable in the plugin data directory. Defaults are written only when files are missing: updating the plugin does not overwrite existing configurations.
- The rename prompts are configured in `gui/homes.yml` using `home_rename` and `home_rename_actionbar`.

## Differences and testing

Homes use JSON by default, with optional SQLite and experimental MySQL/MariaDB
backends. Redis cross-server transport and EssentialsX import
are not available. GUI behavior depends on Pumpkin's inventory API;
the close-screen workaround is Java-client-specific.

New homes record both the world folder and dimension. Older home records are preserved; if their world name matches several loaded dimensions, teleporting is refused rather than guessing. Set those homes again in the correct dimension, or restore the correct dimension identifier from a trusted backup.

JSON saves use atomic file replacement; SQL saves use transactions. Failed
changes are rolled back in memory and reported to the player. A MySQL/MariaDB
save error disables further writes until restart because a disconnected COMMIT
may have an unknown outcome. Keep regular backups.

The JSON and SQLite backends are two different files. Switching between them does not move the homes, and the file that is left behind is left exactly as it was. Run `/ahome import <backend>` after switching to copy them into the new backend.

Storage settings take effect after a restart. Each backend is intended for one
plugin instance; the in-memory cache is not refreshed from other servers.
The WASI SQLite VFS does not provide database file locking.

### Database regression test

The integration test requires a disposable database and an account that can
create tables and triggers. Set `MODERNHOME_TEST_MYSQL_HOST`, `PORT`, `USER`,
`PASSWORD`, and `DATABASE` (all with the same prefix), then run:

```sh
cargo test real_database_round_trip_and_rollback -- --ignored
```

The pure logic is unit-tested; GUI, teleport and event handling still require an in-game check. On a scratch server, test setting, renaming and deleting a home, teleport countdown and cancellation, admin permissions and a restart. Check the screens with a real client.
