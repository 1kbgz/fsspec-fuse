# How to mount a native Rust data view

Use a native `fsspec_data::DataViewFileSystem` as the filesystem passed to `FsspecFuse`.
This route renders and writes tables in Rust without a Python fallback. It requires the
native-view API added in [fsspec-data #125](https://github.com/1kbgz/fsspec-data/pull/125); the integration test project pins that commit
until a package release contains it.

## Mount a configured view

Construct the view from your `DataSource`, or use `DataViewFileSystem::from_filesystem`
to render recognized files on an existing filesystem. For table writes, construct it with
`DataViewFileSystem::writable` and explicitly bound sinks. Then pass the view to FUSE:

```rust
use std::path::Path;
use std::sync::Arc;
use fsspec_fuse::{config, spawn, FsspecFuse};

let fuse = FsspecFuse::new(Arc::new(view), "")
    .native_writes(true)
    .source_url("dataview://");
let settings = config("tables", 4, false);
let session = spawn(fuse, Path::new("/mnt/tables"), &settings)?;
// Retain session while the mount is in use. Dropping it unmounts the view.
# Ok::<(), Box<dyn std::error::Error>>(())
```

Use `config("tables", 4, true)` for a read-only mount. Native staged writes require a
kernel supporting atomic `O_TRUNC`; the mount fails to initialize if that capability is
missing. Python and CLI mounts retain their existing buffering behavior.

## Replace or append table records

Write one complete encoded file to an existing table representation. For example, with
an `orders.csv` representation and an integer `id` column:

```python
with open("/mnt/tables/orders.csv", "wb") as file:
    file.write(b"id\n1\n2\n")

with open("/mnt/tables/orders.csv", "ab") as file:
    file.write(b"id\n3\n")
```

The append upload includes its own header because the data view decodes it as a complete
CSV file and appends its records. Parquet, Arrow IPC streams, JSONL, and Avro uploads use
the same complete-file contract. Bind the corresponding formats in the view mapping.

FUSE forwards bytes to one staged native handle. The view controls spooling and input
limits. Closing or syncing publishes the upload once; repeated flush, sync, and release
requests do not publish it again. Do not write more bytes after a successful sync on that
handle. Opening for read/write, overwriting arbitrary byte offsets, and standalone
truncation are unsupported in this mode. Reads remain seekable.

## Handle write failures

Check errors from writes, sync, and close. Malformed input and limit violations discard
the upload. Closing an incomplete Parquet file, for example, fails instead of publishing
a partial table. Dropping the mount discards unfinished native handles.

FUSE returns a commit failure without retrying or reopening the destination. An uncertain
publication may already be visible, so do not blindly repeat the upload. For durable
recovery, use the typed `EncodedTableFile` API to save a backend recovery token and resolve
the original publication. The filesystem interface does not expose those typed tokens.

## Run the integration checks

From a source checkout, run the tests for native reads, replacement, append, rollback,
and upload limits:

```console
cargo test --manifest-path integration/native-data-view/Cargo.toml
```

On a machine with a working FUSE device, run the real mount test:

```console
cargo test --manifest-path integration/native-data-view/Cargo.toml --test mount -- --ignored
```

The separate test project pins fsspec-data for cross-repository validation. The published
fsspec-fuse library does not depend on fsspec-data.
