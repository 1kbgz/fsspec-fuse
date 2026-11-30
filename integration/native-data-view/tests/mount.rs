//! Exercise the native Arrow/source/sink/FUSE route without a Python interpreter.
use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::{
    array::{ArrayRef, Int64Array, RecordBatch},
    datatypes::SchemaRef,
};
use fsspec_data::{
    manifest::{ManifestReader, ReadLimits, Selection},
    sink::{SinkOptions, WriteMode},
    CancellationToken, DataSink, DataSinkRegistry, DataSource, DataSourceRegistry,
    DataViewFileSystem, DecodedStream, Facet, ManifestTableSink, Node, RegisteredSink, Result,
    SinkBinding, SinkDataSource, StreamOptions, TableWriteOptions, ViewOptions,
};
use fsspec_fuse::FsspecFuse;
use fsspec_rs::{ErrorKind, FsError, FsOptions, MemoryFs, OperationError};
use fuser::{Errno, INodeNo};

struct Tables {
    fs: Arc<MemoryFs>,
}
impl Tables {
    fn snapshot(&self) -> Arc<fsspec_data::manifest::Snapshot> {
        Arc::new(
            ManifestReader::new(self.fs.clone(), "orders", ReadLimits::default())
                .unwrap()
                .read(Selection::Latest)
                .unwrap(),
        )
    }
    fn values(&self) -> Vec<i64> {
        self.scan("orders", StreamOptions::default(), CancellationToken::new())
            .unwrap()
            .flat_map(|b| {
                b.unwrap()
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect()
    }
}
impl DataSource for Tables {
    fn describe(&self, path: &str) -> Result<Node> {
        match path.trim_matches('/') {
            "" => Ok(Node::new("", [Facet::Children])),
            "orders" => Ok(Node::new("orders", [Facet::Table])),
            _ => Err(FsError::NotFound(path.into()).into()),
        }
    }
    fn children(&self, _: &str) -> Result<Vec<Node>> {
        Ok(vec![self.describe("orders")?])
    }
    fn schema(&self, _: &str) -> Result<SchemaRef> {
        Ok(Arc::new(self.snapshot().manifest().schema.clone()))
    }
    fn scan(
        &self,
        _: &str,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        self.snapshot().scan(Default::default(), options, cancel)
    }
}
fn mount() -> (Arc<Tables>, FsspecFuse) {
    let fs = Arc::new(MemoryFs::new());
    let sink = ManifestTableSink::new(fs.clone(), "orders");
    let batch =
        RecordBatch::try_from_iter([("id", Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef)])
            .unwrap();
    let mut writer = sink
        .open_writer(batch.schema(), WriteMode::Create, SinkOptions::default())
        .unwrap();
    writer.write_batch(0, "seed", &batch).unwrap();
    writer.commit().unwrap();
    let source = Arc::new(Tables { fs });
    let sources = DataSourceRegistry::new();
    let configured_source = source.clone();
    sources
        .register(
            "tables",
            move |_: &str, _: &FsOptions| {
                Ok((
                    configured_source.clone() as Arc<dyn DataSource>,
                    "orders".into(),
                ))
            },
            false,
        )
        .unwrap();
    let sinks = DataSinkRegistry::new();
    let configured_sink = RegisteredSink::new(sink, |options| {
        if options != serde_json::json!({}) {
            return Err(OperationError::Detailed {
                kind: ErrorKind::Invalid,
                message: "unexpected writer options".into(),
                retry_safe: false,
            });
        }
        Ok(SinkOptions::default())
    });
    sinks
        .register(
            "tables",
            move |_: &str, _: &FsOptions| Ok(configured_sink.clone()),
            false,
        )
        .unwrap();
    let url = "tables://orders";
    let (registered_source, path) = sources.open(url, &FsOptions::new()).unwrap();
    let sink = sinks.open(url, &FsOptions::new()).unwrap();
    let writable = Arc::new(SinkDataSource::new(
        registered_source,
        BTreeMap::from([(
            path,
            SinkBinding::new(sink, [WriteMode::Append, WriteMode::Replace]).unwrap(),
        )]),
    ));
    let options = ViewOptions {
        mapping: BTreeMap::from([("table".into(), vec!["csv".into(), "parquet".into()])]),
        ..Default::default()
    };
    let view = DataViewFileSystem::writable(
        writable,
        "",
        options,
        serde_json::json!({}),
        TableWriteOptions {
            spool_max_size: 1,
            max_input_bytes: 32,
            ..Default::default()
        },
    )
    .unwrap();
    (
        source,
        FsspecFuse::new(Arc::new(view), "")
            .native_writes(true)
            .read_only(false),
    )
}
#[test]
fn native_mount_reads_replaces_and_appends_table_records() {
    let (source, mount) = mount();
    let ino = mount.lookup_entry(INodeNo::ROOT, "orders.csv").unwrap().ino;
    let read = mount.open_file(ino).unwrap();
    assert_eq!(mount.read_at(read, 0, 100).unwrap(), b"id\n1\n2\n");
    mount.close_file(read).unwrap();
    let write = mount.open_for_write(ino, true).unwrap();
    mount.write_at(write, 0, b"id\n3\n").unwrap();
    assert_eq!(source.values(), [1, 2]);
    mount.sync_file(write).unwrap();
    mount.sync_file(write).unwrap();
    mount.close_file(write).unwrap();
    assert_eq!(source.values(), [3]);
    let size = mount.attributes(ino).unwrap().size;
    let append = mount.open_for_append(ino).unwrap();
    mount.write_at(append, size, b"id\n4\n").unwrap();
    mount.close_file(append).unwrap();
    assert_eq!(source.values(), [3, 4]);
    let append = mount.open_for_append(ino).unwrap();
    mount.write_at(append, size + 5, b"id\n5\n").unwrap();
    mount.close_file(append).unwrap();
    assert_eq!(source.values(), [3, 4, 5]);
}
#[test]
fn native_mount_aborts_bad_offsets_bad_data_and_large_uploads() {
    let (source, mount) = mount();
    let ino = mount.lookup_entry(INodeNo::ROOT, "orders.csv").unwrap().ino;
    let write = mount.open_for_write(ino, true).unwrap();
    mount.write_at(write, 0, b"id\n3\n").unwrap();
    assert_eq!(mount.write_at(write, 0, b"id\n4\n"), Err(Errno::EINVAL));
    assert!(mount.sync_file(write).is_err());
    assert!(mount.close_file(write).is_err());
    let write = mount.open_for_write(ino, true).unwrap();
    mount.write_at(write, 0, b"wrong\n5\n").unwrap();
    assert!(mount.sync_file(write).is_err());
    assert!(mount.sync_file(write).is_err());
    assert!(mount.close_file(write).is_err());
    let write = mount.open_for_write(ino, true).unwrap();
    assert!(mount.write_at(write, 0, &[b'a'; 33]).is_err());
    assert!(mount.close_file(write).is_err());
    assert_eq!(source.values(), [1, 2]);
    assert_eq!(mount.open_for_write(ino, false), Err(Errno::EOPNOTSUPP));
    assert_eq!(mount.truncate(ino, None, 0), Err(Errno::EOPNOTSUPP));
    assert!(mount.create_file(INodeNo::ROOT, "new.csv").is_err());
}
#[test]
fn dropping_mount_aborts_unpublished_handles() {
    let (source, mount) = mount();
    let ino = mount.lookup_entry(INodeNo::ROOT, "orders.csv").unwrap().ino;
    let write = mount.open_for_write(ino, true).unwrap();
    mount.write_at(write, 0, b"id\n3\n").unwrap();
    drop(mount);
    assert_eq!(source.values(), [1, 2]);
}

#[test]
#[ignore = "requires a working FUSE mount device"]
fn mounted_native_table_accepts_filesystem_writes() {
    use std::io::Write;
    let (source, mount) = mount();
    let dir = tempfile::tempdir().unwrap();
    let config = fsspec_fuse::config("native-data-view-test", 1, false);
    let session = fsspec_fuse::spawn(mount, dir.path(), &config).unwrap();
    let path = dir.path().join("orders.csv");
    assert_eq!(std::fs::read(&path).unwrap(), b"id\n1\n2\n");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    file.write_all(b"id\n3\n").unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert_eq!(source.values(), [3]);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"id\n4\n").unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert_eq!(source.values(), [3, 4]);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"id\n5\n").unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert_eq!(source.values(), [3, 4, 5]);
    drop(session);
}

struct ExternalArrowCodec;
impl fsspec_data::Codec for ExternalArrowCodec {
    fn format(&self) -> fsspec_data::DataFormat {
        fsspec_data::DataFormat::new("external-arrow").unwrap()
    }
    fn capabilities(&self) -> fsspec_data::CodecCapabilities {
        fsspec_data::ArrowIpcCodec.capabilities()
    }
    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn std::io::Write + Send>,
    ) -> Result<Box<dyn fsspec_data::CodecWriter>> {
        fsspec_data::ArrowIpcCodec.start_owned_writer(schema, output)
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        fsspec_data::ArrowIpcCodec.decode_stream(data, schema, options, cancel)
    }
}
fn custom_codec_mount() -> (FsspecFuse, Vec<u8>) {
    use fsspec_data::{register_codec, Codec};
    use fsspec_rs::FileSystem;
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| register_codec(ExternalArrowCodec, false).unwrap());
    let fs = Arc::new(MemoryFs::new());
    let batch =
        RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![4, 8])) as ArrayRef)])
            .unwrap();
    let encoded = fsspec_data::ArrowIpcCodec
        .encode(batch.schema(), &[batch])
        .unwrap();
    fs.pipe_file("rows.arrow", &encoded).unwrap();
    let source = Arc::new(fsspec_data::FileDataSource::new(fs));
    let options = ViewOptions {
        mapping: BTreeMap::from([("table".into(), vec!["external-arrow".into()])]),
        ..Default::default()
    };
    let view = DataViewFileSystem::new(source, "", options).unwrap();
    (FsspecFuse::new(Arc::new(view), ""), encoded)
}
#[test]
fn registered_codec_renders_through_fuse() {
    let (mount, expected) = custom_codec_mount();
    let ino = mount
        .lookup_entry(INodeNo::ROOT, "rows.external-arrow")
        .unwrap()
        .ino;
    let file = mount.open_file(ino).unwrap();
    assert_eq!(
        mount.read_at(file, 0, expected.len() as u32).unwrap(),
        expected
    );
    mount.close_file(file).unwrap();
}
#[test]
#[ignore = "requires a working FUSE mount device"]
fn mounted_registered_codec_renders_file() {
    let (mount, expected) = custom_codec_mount();
    let dir = tempfile::tempdir().unwrap();
    let config = fsspec_fuse::config("custom-codec-test", 1, true);
    let session = fsspec_fuse::spawn(mount, dir.path(), &config).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("rows.external-arrow")).unwrap(),
        expected
    );
    drop(session);
}
