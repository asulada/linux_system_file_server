# System File Server

[中文](README.md) | English

A high-performance Linux filesystem indexing and search server written in Rust. It provides real-time file watching, full-text search, and a web management UI (open http://localhost:9102/).

## Features

- 🚀 **High-performance index**: compact SoA arrays and a string pool for fast file indexing
- 🔍 **Smart search**: keyword search (strict whole-word / loose substring modes), sorting and filtering
- 👁️ **Real-time watching**: inotify-based filesystem monitoring with automatic index updates
- 💾 **Persistent storage**: index snapshots and WAL (Write-Ahead Logging)
- 🔐 **JWT authentication**: JWT-based user authentication
- 🌐 **Web UI**: Vue + Element UI frontend
- 📊 **File management**: delete files, export invalid files, and related operations
- 🕒 **Change detection**: query changes in a directory and time range, list directory entries, and compare directory digests (can detect deletions)
- 🗑️ **Deletion history**: delete/move-out events are stored in SQLite (disabled by default; enable with `historyEnabled: true`), queryable across restarts by time range, subtree, or reason
- ⚡ **Concurrency**: concurrent scanning and multithreaded HTTP request handling

## Tech Stack

### Backend
- **Rust** (edition 2021) - programming language
- **Standard library `TcpListener` + fixed-size thread pool** - HTTP server
- **serde / serde_yaml** - configuration parsing
- **hmac / sha2 / base64** - JWT authentication
- **Roaring Bitmap** - compressed bitmap index
- **rusqlite (bundled)** - SQLite storage for deletion history
- **inotify (via libc)** - Linux filesystem watching

### Frontend
- **Vue 2.7.10** - frontend framework
- **Element UI 2.15.10** - UI component library
- **Axios** - HTTP client

## Project Structure

```
system_file_server/
├── rust/                        # Server implementation (Rust)
│   ├── src/
│   │   ├── main.rs              # sfs-index CLI entry (benchmarks/self-checks)
│   │   ├── bin/sfsd.rs          # sfsd HTTP server entry
│   │   ├── bin/sfs_migrate.rs   # Go index migration tool
│   │   ├── bin/sfs_compactbench.rs # Compaction phase timing tool
│   │   ├── engine.rs            # Index, queries, and incremental updates
│   │   ├── node.rs              # SoA node storage
│   │   ├── ngram.rs             # n-gram inverted index
│   │   ├── pool.rs              # Name string pool
│   │   ├── sortidx.rs           # Empty placeholder (old full-index sort arrays are deprecated)
│   │   ├── persist/             # Snapshots, WAL, delta segment merging
│   │   └── server/              # HTTP, auth, index service, inotify, root path config
│   ├── preflight.py             # Pre-deployment checks
│   └── Cargo.toml               # Rust dependencies and release profile
├── main/static/index-go.html    # Frontend page (default static_dir is main/static)
├── go.yaml                      # Configuration file (legacy filename kept)
├── docs/                        # Design notes, decisions, and test evidence
├── README.md                    # Chinese README
└── README.en.md                 # English README
```

## Quick Start

### Requirements

- Rust toolchain (Cargo, edition 2021)
- Linux (inotify is used for filesystem watching)
- Enough memory for the index

### Installation

1. **Clone the repository**
```bash
git clone <repository-url>
cd system_file_server
```

2. **Build**
```bash
cargo build --release --manifest-path rust/Cargo.toml
```

3. **Configure**

Edit `go.yaml` (logs go to stderr; no `log` section is needed):

```yaml
# Root directories to index
roots:
  - /root/go/2
  - /root/go/5

# Excluded file suffixes
excludeSuffix:
  - .log
  - .torrent
  - .llc
  - .swp
  - .swx
  - "4913"
  - "~"

# Snapshot path (empty = no snapshot; full scan on every start)
snapshotPath: ./index.db

# Administrator credentials
account: admin
password: admin

# JWT secret (change in production)
jwtSecret: your-super-secret-key-here-2024

# WAL settings
walPath: ./index.db.wal
walMaxBytes: 16777216  # Force a checkpoint once WAL exceeds this size (default 16MB)

# Internal (token-free) listener address; loopback only by default; empty = disabled
# For containers/other hosts, use 0.0.0.0:9103 and restrict source IPs
innerAddr: 127.0.0.1:9103

# Watch IN_ATTRIB (chmod / chown / utimensat)? Default false.
# Needed for timestamp-only changes (rsync -t, tar restoring times), but
# chmod -R / rsync --perms can multiply event volume; see "Event Volume" below
watchAttrib: false

# Delta merging: merge when total delta size exceeds 1/N of the baseline (default 4, i.e. 1/4)
deltaMergeRatio: 4
# Hard cap on delta segment count (default 256); only a safety net when size-based merging never triggers
maxDeltaFiles: 256

# Mount state polling interval in seconds (default 60)
# Only bounds how long after a mount returns watches are restored; unmount freezing is event-driven
# Use 10 for network filesystems that need faster recovery; 60 is fine for local disks
mountCheckInterval: 60

# Root type file (mount/normal); empty = root-types.yaml next to the config file
rootConfigPath: ./root-types.yaml
```

See [`go.yaml`](go.yaml) for all configuration keys, defaults, and inline comments; see [`docs/rust实现与测试记录.md`](docs/rust实现与测试记录.md) for implementation and test records (Chinese).

4. **Run the server**
```bash
./rust/target/release/sfsd -c go.yaml -l 0.0.0.0:9102
```
Common flags: `-c/--config` (default `go.yaml`), `-l/--listen` (default `0.0.0.0:19102`), `-r/--root` (repeatable, overrides `roots` in config), `-t/--threads` (default 8), `--loose` (disable strict keyword matching), `--rescan` (force a manual full rescan), `-h/--help`.

5. **Open the app**

Open in a browser: `http://localhost:9102/`

Default login:
- Username: `admin`
- Password: `admin`

### Build and Deployment

**Rust (current server):**
```bash
cd rust
cargo build --release
```

Artifacts:
- `rust/target/release/sfsd`: HTTP server
- `rust/target/release/sfs-index`: index self-check and benchmark tool
- `rust/target/release/sfs_migrate`: Go index migration tool
- `rust/target/release/sfs_compactbench`: compaction phase timing tool

See [`docs/rust实现与测试记录.md`](docs/rust实现与测试记录.md) and [`go.yaml`](go.yaml) for all flags, configuration keys, and preflight checks.

### systemd

`rust/sfsd.service` is a template adapted from the original Go unit (default deployment directory `/mnt/nfts1/go/file_listen`, port 9102, `Restart=always`, `KillSignal=SIGINT`, stderr to journald):

```bash
sudo cp rust/sfsd.service /etc/systemd/system/sfsd.service
sudo systemctl daemon-reload
sudo systemctl enable --now sfsd
journalctl -u sfsd -f
```

Stop any old service on port 9102 before starting; adjust `WorkingDirectory`, `ExecStart`, and `RequiresMountsFor` if your paths or data disks differ.

### GitHub Packaging

Push a `v*` tag (for example `v2.0.0`) or manually run the `Build Release Package` workflow. It builds a Linux x86_64 archive plus a `.sha256` file:

- Archive: `system-file-server-<version>-linux-x86_64.tar.gz`
- Contents: `sfsd`, `sfs-index`, `sfs_migrate`, `preflight.py`, `sfsd.service`, `go.yaml`, `README.md`, `README.en.md`, `main/static/index-go.html`
- Tag pushes automatically create a GitHub Release and upload the archive and checksum
- Local release: `./release.sh 2.0.0` (creates and pushes tag `v2.0.0` and pushes the current branch)

## API

### Authentication

#### Login
- **URL**: `/filess/login`
- **Method**: `POST`
- **Request body**:
```json
{
  "name": "admin",
  "pwd": "admin"
}
```
- **Response**: returns a JWT token

### File Search

#### Search files
- **URL**: `/filess/search`
- **Method**: `POST`
- **Auth**: JWT token required
- **Request body**:
```json
{
  "offset": 0,
  "limit": 10,
  "key": ["keyword1", "keyword2"],
  "sortBy": "time"
}
```
- **Response**: list of search results

### File Management

#### Create virtual files
- **URL**: `/filess/create`
- **Method**: `POST`
- **Auth**: JWT token required
- **Request body**:
```json
{
  "names": ["filename1", "filename2"]
}
```

#### Delete files
- **URL**: `/filess/delete`
- **Method**: `POST`
- **Auth**: JWT token required
- **Request body**:
```json
{
  "path": "/path/to/file"
}
```

#### Delete invalid nodes
- **URL**: `/filess/deleteInvalid`
- **Method**: `POST`
- **Auth**: JWT token required
- **Request body**:
```json
{
  "id": 12345
}
```

#### Export invalid files
- **URL**: `/filess/exportInvalid`
- **Method**: `POST`
- **Auth**: JWT token required
- **Response**: downloads a JSON file

### Directory Change Detection

#### Check whether files under a directory changed within a time range
- **URL**: `/filess/changed`
- **Method**: `POST`
- **Auth**: JWT token required (header `token`); internal services can use the token-free internal port described in "Internal Port" below
- **Request body** (`start`/`end` may be omitted: omitted `start` means no lower bound; omitted `end` means up to now):
```json
{
  "path": "/root/go/2",
  "start": "2026-12-01 00:00:00",
  "end": "2026-12-02 12:00:00",
  "recursive": true,
  "includeDirs": false,
  "limit": 100
}
```
- **Time formats**: numbers are Unix timestamps (seconds; values above 1e12 are treated as milliseconds). Strings accept `2006-01-02 15:04:05`, `2006-01-02 15:04`, `2006-01-02`, `2006/01/02 15:04:05`, and RFC3339, parsed in the server's local timezone. Both range ends are inclusive.
- **Parameters**:
  - `path`: required, absolute path under an indexed `roots` entry in `go.yaml`; may also be a single file
  - `recursive`: include subdirectories; default `true`
  - `includeDirs`: also count directory mtime matches; default `false` (files only)
  - `limit`: maximum number of items in `files`; default 100, max 1000; `count` is always the complete number of matches
  - `beforeModTime` / `beforeId`: cursor pagination; return only matches strictly older than the cursor. Omit both on the first request; while `hasMore: true`, pass the previous page's `nextModTime` / `nextId`. The cursor key is `(mtime, id)`, so files in the same second are neither skipped nor duplicated. Negative `beforeModTime` returns 400.
- **Response**:
```json
{
  "status": 200,
  "message": "",
  "data": {
    "path": "/root/go/2",
    "start": 1764518400,
    "startSet": true,
    "startText": "2026-12-01 00:00:00",
    "end": 1764648000,
    "endSet": true,
    "endText": "2026-12-02 12:00:00",
    "changed": true,
    "count": 12,
    "returned": 12,
    "truncated": false,
    "hasMore": false,
    "nextModTime": 0,
    "nextId": 0,
    "latestModTime": 1764647000,
    "latestText": "2026-12-02 11:43:20",
    "scanned": 358,
    "elapsedMs": 1.284,
    "files": [
      {
        "id": 12345,
        "name": "a.txt",
        "path": "/root/go/2/a.txt",
        "size": 1024,
        "modTime": 1764647000,
        "modTimeText": "2026-12-02 11:43:20",
        "isDir": false
      }
    ]
  }
}
```
- **Response fields**:

  The outer envelope is uniform across endpoints:

  | Field | Type | Description |
  | --- | --- | --- |
  | `status` | int | HTTP status code; 200 means success; 400/401/404/500 are described in "Error responses" |
  | `message` | string | Failure reason; empty string on success |
  | `data` | object | Query result; `null` on failure |

  `data` fields:

  | Field | Type | Description |
  | --- | --- | --- |
  | `path` | string | Actual queried path (normalized via `filepath.Clean`) |
  | `start` | int | Effective start time (Unix seconds); `0` when `start` was omitted |
  | `startSet` | bool | Whether the request explicitly supplied `start`; `false` means no lower bound (from 1970) |
  | `startText` | string | Local-time text of `start`; empty string when `startSet=false` |
  | `end` | int | Effective end time (Unix seconds); current server time when omitted |
  | `endSet` | bool | Whether the request explicitly supplied `end` |
  | `endText` | string | Local-time text of `end`, format `2006-01-02 15:04:05` |
  | `changed` | bool | **The core answer**: whether any item matched in the range; equivalent to `count > 0` |
  | `count` | int | Total number of matching changes (complete, not truncated by `limit`) |
  | `returned` | int | Number of items actually returned in `files`; equals `min(count, limit)` |
  | `truncated` | bool | `true` when `count > returned`, meaning the list was limited by `limit` (`count` remains accurate) |
  | `hasMore` | bool | Whether older matches exist after this page; use the cursor to continue |
  | `nextModTime` / `nextId` | int64 / uint64 | Next-page cursor (last item's `modTime` / `id`); both `0` when `hasMore: false` |
  | `latestModTime` | int64 | Newest matching `mtime` (Unix seconds), `0` if none; usable as `start` for the next incremental query |
  | `latestText` | string | Local-time text of `latestModTime`; empty string if none |
  | `scanned` | int | Number of index nodes visited during this query (including non-matches and directories) |
  | `elapsedMs` | float | Server-side elapsed time in milliseconds (query only, excludes network) |
  | `files` | array | Items sorted by `modTime` descending (newest first), at most `limit`; empty array `[]` when none |

  Each `files[]` item:

  | Field | Type | Description |
  | --- | --- | --- |
  | `id` | uint64 | Index node ID (directory flag bit removed, i.e. the real ID) |
  | `name` | string | File name (without directory) |
  | `path` | string | Absolute path |
  | `size` | int64 | File size in bytes; typically 0 for directories |
  | `modTime` | int64 | Modification time (Unix seconds); matching compares this with `[start, end]` |
  | `modTimeText` | string | Local-time text of `modTime` |
  | `isDir` | bool | Whether this is a directory; can only be `true` when `includeDirs: true` |

- **Error responses** (`data` is `null`, `message` explains the reason; messages are returned in Chinese):

  | status | Example `message` | Trigger |
  | --- | --- | --- |
  | 400 | `path 不能为空` | Missing or empty `path` |
  | 400 | `path 必须是绝对路径，例如 /root/go/2` | `path` is not absolute |
  | 400 | `start(…) 不能晚于 end(…)` | Reversed time range |
  | 400 | `start 时间格式无法识别: "…"` | Time string matches no supported format |
  | 400 | `参数错误：…` | Invalid JSON or wrong field type |
  | 401 | (empty body, not the JSON envelope) | Missing or invalid `token` header on the main port (never on the internal port) |
  | 404 | `路径未被索引：…` | Path is outside `roots` in `go.yaml`, or the initial scan has not finished |
  | 500 | — | Internal server error; see logs |

- **Matching logic and limitations** (important):
  - A match is based on the index node's recorded `mtime` (from `stat`, second precision) falling inside `[start, end]`. The query only reads the in-memory index and does not scan disk, so results depend on the current index state.
  - **Deletions are not detected**: if a file is created and removed within the window, or removed during the window, its node no longer exists. To detect deletions, compare `/filess/digest` before and after (see "Directory Digest").
  - **Moves/renames**: moved-in files keep their original `mtime`; if that `mtime` is earlier than the window start, they will not match. You only see them appearing at the new path.
  - Files excluded by `excludeSuffix` never enter the index and never match.
  - A path outside the index returns 404; wait for the initial scan or add the directory to `roots`.
  - For incremental polling, use `latestModTime` as the next query's `start`; changes in the same second may be seen again, which is safer.

- **Pagination**: `limit` is capped at 1000; use cursors for larger results. Offset pagination is unsafe here because results are popped by `mtime` and ties within the same second have no stable order, so the API uses a `(mtime, id)` cursor:

```bash
before_mt=0; before_id=0; page=1
while :; do
  resp=$(curl -s -X POST 127.0.0.1:9102/filess/changed \
    -H "token: $TOKEN" -H 'Content-Type: application/json' \
    -d "{\"path\":\"/root/go/2\",\"limit\":500,\"beforeModTime\":$before_mt,\"beforeId\":$before_id}")
  echo "$resp" | jq -r '.data.files[].path'       # this page
  [ "$(echo "$resp" | jq -r '.data.hasMore')" = "true" ] || break
  before_mt=$(echo "$resp" | jq -r '.data.nextModTime')
  before_id=$(echo "$resp" | jq -r '.data.nextId')
done
```

  - The cursor is strictly "earlier than"; files written during pagination (with newer `mtime`) cannot be inserted into later pages and duplicated.
  - `count` is always the full match count for the time window, independent of cursor and `limit`; the total number of paged items equals the first page's `count`.

### Directory Listing

#### List files and subdirectories in a directory
- **URL**: `/filess/list`
- **Method**: `POST`
- **Auth**: JWT token required; internal services can use the token-free internal port described below
- **Request body**:
```json
{
  "path": "/root/go/2",
  "recursive": false,
  "onlyDirs": false,
  "onlyFiles": false,
  "sortBy": 1,
  "sortOrder": 1,
  "offset": 0,
  "limit": 200
}
```
- **Parameters**:
  - `path`: required, absolute path under `roots` in `go.yaml`; may be a single file, in which case `items` contains just that file
  - `recursive`: include subdirectories; default `false` (direct children only). Recursive listing truncates above 200,000 items with `truncated: true`; do not use it to flatten million-entry directories
  - `onlyDirs` / `onlyFiles`: mutually exclusive filters; both `true` returns 400
  - `sortBy`: `0` time (default), `1` name, `2` size; `sortOrder`: `0` descending (default), `1` ascending — same convention as `/filess/search`
  - `offset` / `limit`: pagination; default `limit` 200, max 2000
- **Response** (`data`):
```json
{
  "path": "/root/go/2",
  "isDir": true,
  "recursive": false,
  "count": 358,
  "offset": 0,
  "limit": 200,
  "returned": 200,
  "hasMore": true,
  "truncated": false,
  "scanned": 358,
  "elapsedMs": 0.412,
  "items": [
    {
      "id": 12345,
      "name": "a.txt",
      "path": "/root/go/2/a.txt",
      "size": 1024,
      "modTime": 1764647000,
      "modTimeText": "2026-12-02 11:43:20",
      "isDir": false,
      "invalid": false
    }
  ]
}
```
- **Response fields**:

  | Field | Type | Description |
  | --- | --- | --- |
  | `path` | string | Normalized queried path |
  | `isDir` | bool | Whether the requested `path` is a directory; if `false`, `items` contains only that file |
  | `recursive` | bool | Whether this listing was recursive |
  | `count` | int | Total filtered count before pagination, not the page count |
  | `offset` / `limit` | int | Echoed pagination parameters |
  | `returned` | int | Actual number of `items` returned |
  | `hasMore` | bool | Whether another page exists (`offset + returned < count`) |
  | `truncated` | bool | Recursive collection hit the 200,000 limit; `count` then reflects only collected items |
  | `scanned` | int | Number of index nodes visited |
  | `elapsedMs` | float | Server elapsed time in milliseconds |
  | `items` | array | Entry list; `[]` (not `null`) when empty |

  Each `items[]` item:

  | Field | Type | Description |
  | --- | --- | --- |
  | `id` | uint64 | Index node ID (directory flag bit removed) |
  | `name` | string | File name (without directory) |
  | `path` | string | Absolute path |
  | `size` | int64 | Size in bytes; 0 for directories |
  | `modTime` | int64 | Modification time (Unix seconds) |
  | `modTimeText` | string | Local-time text of `modTime` |
  | `isDir` | bool | Whether this is a directory |
  | `invalid` | bool | Whether this is a virtual node (name created via `/filess/create`) |

- **Pagination is stable**: ties in `sortBy` are broken by name, then ID, so pages never skip or duplicate items (the underlying `TreeMap` traversal order is unspecified).

### Directory Digest

#### Compute a digest for a directory subtree
- **URL**: `/filess/digest`
- **Method**: `POST`
- **Auth**: JWT token required; internal services can use the token-free internal port
- **Request body**:
```json
{
  "path": "/root/go/2",
  "recursive": true,
  "includeDirs": true
}
```
- **Parameters**:
  - `path`: required, absolute path
  - `recursive`: include subdirectory contents; default `true`
  - `includeDirs`: count directory entries themselves in the digest; default `true` (deleting a directory changes both digests). With `false`, adding/removing an empty directory does not change `structHash`.
- **Response** (`data`):
```json
{
  "path": "/root/go/2",
  "hash": "8f3c1a02d5e94b77a6c1f0e2b93d4a58",
  "structHash": "1b77ce30a9d248f60e5c1a7b93d0f2e4",
  "recursive": true,
  "includeDirs": true,
  "count": 358,
  "fileCount": 342,
  "dirCount": 16,
  "totalSize": 88473600,
  "latestModTime": 1764647000,
  "latestText": "2026-12-02 11:43:20",
  "scanned": 374,
  "elapsedMs": 0.233
}
```
- **Response fields**:

  | Field | Type | Description |
  | --- | --- | --- |
  | `hash` | string | 32-hex-character **content digest** over `path + mtime + size + type`; changes on add/delete/modify. Directory `size` is excluded (directory size is subtree byte total and may legitimately change after replay/rebuild), but directory `mtime` is included |
  | `structHash` | string | 32-hex-character **structure digest** over `path + type` only; unaffected by mtime/size changes |
  | `count` | int | Entries included in the digest (excluding `path` itself); no directories when `includeDirs=false` |
  | `fileCount` / `dirCount` | int | File / directory counts; `dirCount` is always the real count, independent of `includeDirs` |
  | `totalSize` | int64 | Sum of `size` across all entries (directories count as 0) |
  | `latestModTime` / `latestText` | int64 / string | Newest modification time; `0` / empty string when no entries |
  | `scanned` | int | Number of index nodes visited |
  | `elapsedMs` | float | Server elapsed time in milliseconds; usually similar to `/filess/changed` on the same subtree |

- **How it is computed**: each entry is hashed to 64 bits, and all hashes are summed into a 128-bit digest. Because it is additive rather than an ordered concatenation, the result is traversal-order independent: no sorting, no cached full listing, and only 32 characters to store. It is not a cryptographic hash; it answers "did anything change", not tamper-proofing.
- **Roles of the two digests**: one traversal accumulates both:
  - `hash` mixes `(absolute path, mtime, size, type)`, so **additions, deletions, and modifications all change it**; it is the primary "changed?" signal. Additions and modifications are detected here.
  - `structHash` mixes only `(absolute path, is directory)`, so **pure modifications do not change it**. Its sole purpose is as a **deletion probe**: deletions leave no trace, and "delete one, add one" cancels out in `count`; only `structHash` exposes that the path set itself changed.
  - Clients only need the previous two digests and `count`:

    | structHash | hash | count | Conclusion |
    | --- | --- | --- | --- |
    | — | same | — | no change (no need to inspect structHash) |
    | **same** | **different** | unchanged | **pure modification**, no add/delete/rename |
    | different | different | decreases | **deletion happened** |
    | different | different | increases | addition happened |
    | different | different | unchanged | rename/move, or additions and deletions cancel out |

  - If you only care about deletion, the practical rule is: **`structHash` changed + `count` decreased ⇒ deletion**.
  - Verification: 100,000 mtime-only changes caused 0 false `structHash` changes; 10,000 deletions produced 0 missed reports. Pure modification, delete-one, add-one, rename, and delete-one/add-one all matched the table above.
- **Direction is not in the digest**: the same digest reacts identically to adding one item and removing one item; direction comes from `count`. Likewise, how many items were deleted cannot be derived from the digest — the digest is conserved by "whether", not "how much".
- **Limitations**:
  - It tells **which category** a batch of changes belongs to, not **which specific files**. For exact deleted/modified paths, compare two full `/filess/list` snapshots or use an event stream.
  - When `count` is unchanged but `structHash` changed, you cannot distinguish "rename" from "delete 2 and add 2"; they are equivalent at the aggregate level.
  - "`hash` changed + `/filess/changed` returned `changed: false`" **does not** imply deletion: moved/renamed files keep their old `mtime`, and if it predates the query window, `/changed` cannot see them either. Use the `structHash` rule above for deletions.
  - "Neither `hash` nor `structHash` changed" is reliable: nothing happened in the subtree (files excluded by `excludeSuffix` never participate in digests, just as they never enter the index).

### Deletion History

- **URL**: `POST /filess/history`
- **Description**: paginated queries over deleted or moved-out files and directories. Deleted index entries leave no trace elsewhere; this database is the only record. It is written from inotify events into `deleted.db` (SQLite), so records **survive service restarts and machine reboots**; consumers can fetch them later.
- **Disabled by default**: set `historyEnabled: true` in `go.yaml` to create and write the database. While disabled, no writes occur and this endpoint returns `503 删除历史功能未启用`; an existing database file is left untouched and can be queried again after re-enabling.
- **Request parameters**:

  | Parameter | Type | Required | Description |
  | --- | --- | --- | --- |
  | `path` | string | no | Restrict to a subtree (absolute path); omit to query all |
  | `start` / `end` | number \| string | no | **Deletion time** range; omitted `start`/`end` means unbounded |
  | `reason` | string | no | `deleted` / `moved_out` / `reconcile`; omit for all |
  | `limit` | int | no | Number of items to return; default 200, max 2000 |
  | `beforeDeletedAt` | int64 | no | Cursor: previous page's `nextDeletedAt` |
  | `beforeId` | int64 | no | Cursor: previous page's `nextId` |

- **Example response**:

```json
{
  "status": 200,
  "message": "查询成功",
  "data": {
    "path": "/root/go/2",
    "count": 37,
    "returned": 2,
    "hasMore": true,
    "nextDeletedAt": 1764764812,
    "nextId": 91,
    "retentionDays": 30,
    "pendingInMemory": 0,
    "elapsedMs": 0.412,
    "items": [
      {
        "id": 91,
        "path": "/root/go/2/pkg/old",
        "name": "old",
        "parentPath": "/root/go/2/pkg",
        "isDir": true,
        "size": 211000,
        "modTime": 1764500000,
        "modTimeText": "2026-11-30 14:13:20",
        "deletedAt": 1764764812,
        "deletedAtText": "2026-12-03 17:06:52",
        "reason": "deleted"
      }
    ]
  }
}
```

- **Three `reason` values**:
  - `deleted`: really deleted (`rm`, `rm -rf`, or cross-filesystem `mv`)
  - `moved_out`: renamed out of the watched roots; still exists elsewhere
  - `reconcile`: found missing on disk during reconciliation after an event-queue overflow
- **`pendingInMemory`**: records buffered in memory and not yet flushed. Normally 0; sustained non-zero means very heavy deletion traffic or waiting for the debounce window.

- **Why there is a delay**: writes are debounced per "first-level directory under `roots`". A group flushes after 3 seconds without new deletions (at most 30 seconds total). A query immediately after `rm` may miss the event; wait up to 3 seconds. This lets `rm -rf` of a tree produce one directory record; the kernel emits children before the parent, so without debouncing we would write 100,000 records only to delete them.
- **One directory record represents the whole tree**: `rm -rf dirA` writes only `dirA`; `size` is the pre-deletion subtree byte total, and `items` has no children. Save a `/filess/list` snapshot before deletion if you need the exact list.
- **Cross-filesystem `mv` is recorded as `deleted`**: the kernel implements it as copy + delete, so there is no MOVED event. Only same-filesystem `rename` yields `moved_out`.
- **Compared with `/filess/changed`**: `/changed` sees additions, modifications, and moves **within the time window** (as a file appearing at a new path), but not deletions; `/history` covers only deletions and moves out. Neither covers moves outside the window — that requires a complete event log.

```bash
# Deletion records under a directory
curl -X POST http://127.0.0.1:9102/filess/history \
  -H "token: $TOKEN" -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2","start":"2026-12-01 00:00:00","limit":50}'

# Only real deletions, paginated
curl -X POST http://127.0.0.1:9102/filess/history \
  -H "token: $TOKEN" -H 'Content-Type: application/json' \
  -d '{"reason":"deleted","limit":200,"beforeDeletedAt":1764764812,"beforeId":91}'
```

### Internal Port (Token-Free)

The four read-only query endpoints `/filess/changed`, `/filess/list`, `/filess/digest`, and `/filess/history` are also served on a second port with the same paths and no `token` check, for co-located or intranet services.

- Default address `http://127.0.0.1:9103`, bound to loopback only; requests from other hosts cannot connect
- Controlled by `innerAddr` in `go.yaml` (default `127.0.0.1:9103`); an empty string disables this port
- Only those four routes are registered; everything else returns 404. No write endpoint (`create`/`delete`/`deleteInvalid`/`exportInvalid`) is exposed
- For containers or another host, set `innerAddr` to `0.0.0.0:9103` and restrict source addresses with a firewall/security group
- This port has no authentication: anyone who can connect can read indexed paths. Never expose it to the public internet

```bash
# Internal service examples (no token)
curl -X POST http://127.0.0.1:9103/filess/changed \
  -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2","start":"2026-12-02 00:00:00"}'

curl -X POST http://127.0.0.1:9103/filess/list \
  -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2","limit":50}'

curl -X POST http://127.0.0.1:9103/filess/digest \
  -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2"}'
```

## Core Architecture

### Index System

The server uses a multi-level index:

1. **FileNode**: file nodes storing file metadata
2. **StringStore**: centralized storage for file names and paths
3. **IndexManager**: inverted-index manager for fast keyword search

### Persistence

- **Full snapshot** (`index.db`): binary baseline of the complete index
- **Delta segment** (`index.db.N.delta`): when WAL reaches a checkpoint condition, the current WAL is sealed in place as a delta segment containing only dirty nodes, without rewriting the whole index
- **WAL log**: Write-Ahead Logging so changes not yet checkpointed survive crashes
- **Delta replay**: startup replays "baseline → delta segments (ascending) → WAL"; after sealing WAL into a delta segment, a fresh WAL starts, avoiding repeated replay of the same records

How the files work together:

| Stage | What is written | Notes |
|------|--------|------|
| Startup | Full baseline → delta segments (ascending) → WAL | Loaded in order; later data overrides earlier data |
| Runtime | WAL (batched fsync every 100ms) | Crash loses at most ~100ms |
| WAL exceeds threshold / SIGTERM | WAL sealed into a delta segment (or a new full baseline if merge criteria are met) | Only dirty nodes are written, usually tens of KB |
| Delta total size or count reaches threshold | New full baseline, old delta segments removed | See "Merging" below |

**When the delta chain merges into a full baseline**: the primary criterion is **size** — total delta bytes exceed `1/deltaMergeRatio` of the baseline (default 1/4). In addition, if one checkpoint has dirty nodes exceeding half of the total nodes, a full baseline is written directly (the delta would not be smaller than a full baseline and would add merge cost). `maxDeltaFiles` (default 256) is only a **hard cap** preventing "small total size but unbounded segment count" (repeated restarts with only a few changed files), which would otherwise require opening thousands of small files at startup.

> Why segment count is not the primary criterion: merging rewrites the whole index (about 130MB and several seconds for one million nodes), independent of how much data is in the deltas. Not merging only costs opening/reading a few more files at startup (a few KB each, microseconds). Triggering a full rewrite for a few tiny patches is a loss. With more nodes and costlier rewrites, increase `deltaMergeRatio` so merges happen less often; `maxDeltaFiles` is needed only in extreme cases.

**Cold start**: after scanning finishes, a full baseline is written and the WAL is cleared; scanned nodes never enter the "dirty set", so without writing the snapshot the next start would have to scan again.

> Upgrade note: the current snapshot is `SFSIDX01` v2 (v1 remains readable). A corrupt snapshot, failed validation, or unsupported version is **not** automatically discarded or rescanned; `sfsd` refuses to start and asks for a manual `sfsd --rescan`.
>
> To reset the index, stop the server and run `sfsd --rescan -c <config>`: at startup it deletes the snapshot, all delta segments (`index.db.*.delta`), and the `needs-rescan` marker (same base name with extension replaced by `.needs-rescan`, e.g. `index.needs-rescan`), then cold-scans everything, writes a new snapshot, and clears the WAL. You may also stop the server and delete `index.db` manually (removing the baseline alone triggers a cold scan; rebuilding the snapshot clears old deltas and WAL). Do not expect startup to repair a corrupt `index.db` automatically.

### Search Index (n-gram Inverted Index)

The Rust inverted index lives entirely in memory; there is no disk SQLite backend and no `ngramBackend` / `ngramPath` configuration:

- The baseline uses compact CSR arrays of 64-bit gram hashes and ascending ID lists; deltas append into `FxMap<u64, Vec<u32>>`, and deletions are filtered by the structural `alive` bit.
- After loading a snapshot (or full scan) at startup, the inverted index is built/restored before the HTTP server starts listening.
- Deltas merge automatically beyond a threshold (`ngramCompactMin`, default 500,000; effective threshold is `max(alive nodes at last merge × 2, this value)`).
- Keywords use strict mode by default (`strict_keywords=true`): only whole-word hashes of 1–10 lowercase ASCII letters/digits are accepted; longer keywords, uppercase letters, or symbols return 0 results. Start with `--loose` for lowercase + substring matching.
- Deletion, tombstone reclamation, and inverted-delta merging details: see [`docs/rust实现与测试记录.md`](docs/rust实现与测试记录.md) (Chinese).

### File Watching

Linux inotify watches filesystem changes in real time:
- File creation
- File modification
- File deletion
- File move/rename

### Mount Disappearance and Recovery

When the filesystem containing a watched root is unmounted (disk removed, automount timeout, `umount && mount`), the kernel removes all watches on that disk; remounting **does not** restore them automatically. There are three cases:

| Case | Detection | Action | Cost |
| --- | --- | --- | --- |
| Disk temporarily absent | Root is configured as `mount` but is not currently a mount point, or `IN_UNMOUNT` was received | **Freeze** the index and keep nodes until recovery. At startup, if an unmounted root has nodes in the snapshot, keep them queryable without watching; with no snapshot nodes, do not index it | 0 |
| Same disk returns | Both `source` values non-empty and different → no; else same `st_dev` → yes; else same `fstype`+`source` and equal `blocks` or one side unknown → yes | Rebuild watches only; do not read disk | O(directories) |
| Different disk mounted | None of the identity checks above holds | Clear old nodes under this root + full rescan | O(files) |

Two implementation notes:

- **Receiving `IN_UNMOUNT` immediately marks the root unavailable** without checking whether it is already remounted. If `umount && mount` completes in tens of milliseconds, by the time the event is handled the disk is back; checking current state would conclude "all fine" even though the kernel watches are gone.
- **Clear the old wd mapping before rebuilding watches** (`DeleteWd`). A kernel-invalidated wd left in `PathToWd` makes `addWatch` return early, so watches can never be restored.

The first two cases ("disk temporarily absent", "same disk returns") rely on polling controlled by `mountCheckInterval` (seconds, default 60). In steady state each round only does one mount-point check and one `stat` per root; it does not read disk or traverse the index. It bounds only the recovery delay of the second row — unmount freezing is driven by `IN_UNMOUNT` and is independent of this value. For network disks needing faster recovery, set it to 10.

**There is only one state machine.** An unmounted root at startup no longer gets a separate waiting thread; the sampler handles all roots uniformly. Startup scans only ready roots; an unmounted `mount` root whose nodes exist in the snapshot keeps them queryable without watching, and when the disk returns it goes through the same "not ready → ready" branch (same disk: only rewatching; different disk or no identity record: clear and rescan). `normal` roots do not require a mount point; when a `normal` root is first observed as a mount point at runtime, its entry in `root-types.yaml` is rewritten to `mount` and the root is rescanned.

Each root's **filesystem identity** is persisted to `rootdev.json` (a small JSON file beside the snapshot):

```json
{"/mnt/sfs/root1":{"dev":1792,"fstype":"ext4","source":"/dev/loop0","blocks":57381888},
 "/mnt/sfs/root2":{"dev":1792,"fstype":"ext4","source":"/dev/loop0","blocks":57381888}}
```

It answers one question: when a disk returns after a restart, is it the same disk or a different one?

**Why not rely on a device number alone**: `st_dev` is stable only under the same device node and the same boot. That premise often breaks: loop/dm devices are re-enumerated with new numbers, a swapped disk after reboot may land on the same device node, and **NFS/CIFS allocate a new anonymous device number on every remount**. Using only `st_dev`, every network remount would be treated as a disk swap and trigger a pointless full scan.

The identity check therefore uses several pieces of evidence:

| Criterion | Meaning |
| --- | --- |
| Both `source` values non-empty and different | Immediately different disks (disk swap). Catches a same-capacity replacement whose device number collides after reboot |
| Same `dev` | Same disk (common local-disk path, zero cost) |
| Same `fstype` + same `source`, and same `blocks` or either value unavailable | Same disk. This is the only path that recognizes network remounts |
| None of the above | Different disk: clear and rescan |

| Situation when the mount returns | Action |
| --- | --- |
| Same disk | Rebuild watches only |
| Different disk | Clear old nodes for this root + full rescan |
| No record (first run, file deleted or corrupt) | Conservatively clear and rescan |

The check intentionally errs toward "different": a false swap only costs one extra scan, while a false "same disk" makes the index describe files that do not exist on the new disk. If `rootdev.json` is corrupt or unreadable, it is treated as a first run and startup is not blocked.

Keeping the index on the recovery path is intentional: unmounting is not deletion; clearing it would make consumers that synchronize deletions via `/list` also delete their backups.

### Logging

`sfsd` writes logs to standard error (stderr); redirect it or collect it with systemd:

```bash
./rust/target/release/sfsd -c go.yaml -l 0.0.0.0:9102 2> ./sfsd.log
```

Legacy `log.*` configuration fields no longer take effect; see [`docs/rust实现与测试记录.md`](docs/rust实现与测试记录.md) for all run parameters.

## Performance Optimizations

### Memory and Index Structures

- **SoA node storage**: `NodeStore` stores liveness, name offset/length, parent/child/sibling links, size, mtime, and stable external IDs in parallel arrays; one million nodes use about 30MB, avoiding per-node heap objects and HashMap overhead.
- **String pool**: all file names are stored in one `String` (`NamePool`); nodes keep only `(offset, len)`, and snapshots read/write the entire byte block.
- **Roaring Bitmap**: directory sets and query candidate sets use RoaringBitmap compression to reduce memory.
- **FxHash**: hot ID maps and inverted lists use the lightweight FxHasher to reduce hashing overhead.
- **Tombstone reclamation**: deletion only flips the `alive` bit; when tombstones reach a threshold, `compact()` rearranges arrays to reclaim space.
- **No runtime GC**: Rust has no garbage-collection pauses; index memory is managed by ownership and explicit containers.

### Other Optimizations

- ✅ Batched WAL writes (default 32KB buffer + 100ms flush), reducing system calls
- ✅ Snapshots + delta segments reduce restart scanning
- ✅ Fixed-size worker pool (default 8) for concurrent HTTP requests
- ✅ Search cache avoids repeated computation
- ✅ inotify event batches are merged by path, reducing event volume and duplicate indexing
- ✅ Incremental inverted index merges automatically beyond a threshold, preventing query slowdowns

### Event Volume (`watchAttrib`)

The kernel caps each inotify instance queue at 16384 events (`/proc/sys/fs/inotify/max_queued_events`). When it overflows, the kernel drops events. The server logs `索引可能不完整：inotify 队列溢出，事件已丢弃` and writes a `needs-rescan` marker next to the snapshot (e.g. `index.needs-rescan`), **but does not rebuild the index automatically**. A normal restart still loads the snapshot and keeps the marker; only a manual `sfsd --rescan` deletes the snapshot/deltas/marker and rescans everything. Avoid creating deliberate event floods.

`IN_ATTRIB` (chmod / chown / utimensat) is **not watched by default** because it is a pure event amplifier: every `chmod` generates an event, but handling it only does one `stat` plus size/mtime comparison, usually finding nothing changed. Measurements (Debian 13 / kernel 6.12 / ext4, 500 files):

| Operation | `IN_ATTRIB` events | Real content changes |
| --- | --- | --- |
| `chmod` 500 files | 500 | 0 |
| `utimensat` 500 files | 500 | 500 (only detectable with this flag) |
| `touch` 500 files | 500 | 0 (`touch` opens files, so `IN_CLOSE_WRITE` also fires) |
| `rm` 500 files | 0 | — (`unlink` generates `IN_DELETE`, not `IN_ATTRIB`) |

- Default (`watchAttrib: false`): `chmod -R` / `rsync --perms` produce no events; only timestamp-only tools are missed (`rsync -t`, `tar` restoring times, `python os.utime`). Normal content modifications are unaffected.
- Enabled (`watchAttrib: true`): catches those tools, but `chmod -R` on 100,000 files produces 100,000 events, inevitably overflows the queue, and loses events (requiring a manual `sfsd --rescan` afterwards).
- Effective mask: `watchAttrib=false` → `1992`, `watchAttrib=true` → `1996` (the difference 4 is `IN_ATTRIB`); currently computed internally without a separate log line.

## Notes

⚠️ **Important**:

1. **First start**: all configured roots are scanned; this can take a while
2. **Memory usage**: the index uses memory; reserve enough for large file sets
3. **Platform**: file watching requires Linux
4. **Production**: change the default `jwtSecret` and administrator password
5. **Permissions**: ensure the process can read every configured root

## FAQ

### Q: How do I add a new watched directory?
A: Add the path to `roots` in `go.yaml` and restart the server.

### Q: How do I reduce a large index?
A: Use `excludeSuffix` to skip unnecessary file types, or periodically clean invalid nodes.

### Q: Where are the logs?
A: Logs go to stderr. Redirect with `2> ./sfsd.log` when starting, or collect them with systemd; `log.*` config fields no longer take effect.

### Q: I forgot the administrator password. What now?
A: Edit `account` and `password` in `go.yaml`, then restart the server.

## License

This project is for learning and internal use only.

## Contact

For questions or suggestions, contact the project maintainer.
