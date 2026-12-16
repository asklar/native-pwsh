// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub(super) struct Row {
    pub path: PathBuf,
    pub key: Vec<u8>,
    pub order: usize,
    pub directory: bool,
    pub link: bool,
    pub selected: bool,
    pub traverse: bool,
    pub attributes: u32,
    pub length: u64,
    pub modified: Result<SystemTime, String>,
}

impl Row {
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_mul(4)
            .saturating_add(self.path.as_os_str().len().saturating_mul(8))
            .saturating_add(self.key.len().saturating_mul(2))
            .saturating_add(self.modified.as_ref().err().map_or(0, String::len))
    }

    fn compare(&self, other: &Self, discovery: bool) -> std::cmp::Ordering {
        if discovery {
            self.order.cmp(&other.order)
        } else {
            other
                .directory
                .cmp(&self.directory)
                .then_with(|| self.key.cmp(&other.key))
                .then_with(|| self.order.cmp(&other.order))
        }
    }

    pub fn validate_display(&self) -> Result<(), Unsupported> {
        if self.link {
            return Err(Unsupported::new(
                "ordinary filesystem reparse-point display requires link-target support",
            ));
        }
        self.modified
            .as_ref()
            .map(|_| ())
            .map_err(|error| Unsupported::new(format!("filesystem display timestamp: {error}")))
    }

    pub fn value(&self) -> Result<Value, EngineError> {
        let mut fields = BTreeMap::from([
            ("Name".into(), Value::String(file_name(&self.path)?.into())),
            (
                "FullName".into(),
                Value::String(path_text(&self.path)?.into()),
            ),
            ("PSIsContainer".into(), Value::Bool(self.directory)),
        ]);
        if !self.directory {
            fields.insert(
                "Length".into(),
                Value::Int(
                    i64::try_from(self.length).map_err(|_| {
                        EngineError::new("file length exceeds native integer range")
                    })?,
                ),
            );
        }
        let modified = self
            .modified
            .as_ref()
            .map_err(|error| EngineError::new(error.clone()))?;
        Ok(Value::Object(
            NativeObject::new(ObjectKind::FileSystem, fields).with_display(
                ObjectDisplay::FileSystem {
                    attributes: self.attributes,
                    modified: *modified,
                },
            ),
        ))
    }

    fn write(&self, writer: &mut impl Write) -> Result<(), EngineError> {
        fn bytes(writer: &mut impl Write, value: &[u8]) -> Result<(), EngineError> {
            writer.write_all(&(value.len() as u64).to_le_bytes())?;
            writer.write_all(value)?;
            Ok(())
        }
        bytes(writer, path_text(&self.path)?.as_bytes())?;
        bytes(writer, &self.key)?;
        writer.write_all(&(self.order as u64).to_le_bytes())?;
        writer.write_all(&[
            u8::from(self.directory),
            u8::from(self.link),
            u8::from(self.selected),
            u8::from(self.traverse),
        ])?;
        writer.write_all(&self.attributes.to_le_bytes())?;
        writer.write_all(&self.length.to_le_bytes())?;
        match &self.modified {
            Ok(time) => {
                let (negative, elapsed) = match time.duration_since(UNIX_EPOCH) {
                    Ok(duration) => (0, duration),
                    Err(error) => (1, error.duration()),
                };
                writer.write_all(&[negative])?;
                writer.write_all(&elapsed.as_secs().to_le_bytes())?;
                writer.write_all(&elapsed.subsec_nanos().to_le_bytes())?;
            }
            Err(error) => {
                writer.write_all(&[2])?;
                bytes(writer, error.as_bytes())?;
            }
        }
        Ok(())
    }

    fn read(reader: &mut impl Read, limit: usize) -> Result<Option<Self>, EngineError> {
        fn integer<const N: usize>(reader: &mut impl Read) -> Result<[u8; N], EngineError> {
            let mut value = [0; N];
            reader.read_exact(&mut value)?;
            Ok(value)
        }
        fn bytes(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>, EngineError> {
            let length = usize::try_from(u64::from_le_bytes(integer(reader)?))
                .map_err(|_| EngineError::new("filesystem spill record length overflow"))?;
            if length > limit {
                return Err(EngineError::new(
                    "filesystem spill record exceeds live byte budget",
                ));
            }
            let mut value = vec![0; length];
            reader.read_exact(&mut value)?;
            Ok(value)
        }
        let mut length = [0; 8];
        if reader.read(&mut length[..1])? == 0 {
            return Ok(None);
        }
        reader.read_exact(&mut length[1..])?;
        let length = usize::try_from(u64::from_le_bytes(length))
            .map_err(|_| EngineError::new("filesystem spill path length overflow"))?;
        if length > limit {
            return Err(EngineError::new(
                "filesystem spill path exceeds live byte budget",
            ));
        }
        let mut path = vec![0; length];
        reader.read_exact(&mut path)?;
        let path = PathBuf::from(
            String::from_utf8(path)
                .map_err(|_| EngineError::new("filesystem spill contains a non-Unicode path"))?,
        );
        let key = bytes(reader, limit)?;
        let order = usize::try_from(u64::from_le_bytes(integer(reader)?))
            .map_err(|_| EngineError::new("filesystem spill discovery index overflow"))?;
        let flags: [u8; 4] = integer(reader)?;
        let attributes = u32::from_le_bytes(integer(reader)?);
        let length = u64::from_le_bytes(integer(reader)?);
        let modified = match integer::<1>(reader)?[0] {
            negative @ (0 | 1) => {
                let seconds = u64::from_le_bytes(integer(reader)?);
                let nanos = u32::from_le_bytes(integer(reader)?);
                if nanos >= 1_000_000_000 {
                    return Err(EngineError::new("filesystem spill timestamp is invalid"));
                }
                let duration = Duration::new(seconds, nanos);
                Ok(if negative == 0 {
                    UNIX_EPOCH.checked_add(duration)
                } else {
                    UNIX_EPOCH.checked_sub(duration)
                }
                .ok_or_else(|| EngineError::new("filesystem spill timestamp overflow"))?)
            }
            2 => Err(String::from_utf8(bytes(reader, limit)?)
                .map_err(|_| EngineError::new("filesystem spill error text is invalid"))?),
            _ => {
                return Err(EngineError::new(
                    "filesystem spill timestamp tag is invalid",
                ))
            }
        };
        let row = Self {
            path,
            key,
            order,
            directory: flags[0] != 0,
            link: flags[1] != 0,
            selected: flags[2] != 0,
            traverse: flags[3] != 0,
            attributes,
            length,
            modified,
        };
        if row.bytes() > limit {
            return Err(EngineError::new(
                "filesystem spill record exceeds live byte budget",
            ));
        }
        Ok(Some(row))
    }
}

fn disk(error: EngineError) -> EngineError {
    EngineError::new(format!("filesystem listing spill: {error}"))
}

pub(super) struct Workspace {
    pub path: PathBuf,
    created: std::sync::atomic::AtomicBool,
    retained: AtomicUsize,
    memory_limit: usize,
}

impl Workspace {
    pub fn available(&self) -> usize {
        self.memory_limit - self.retained.load(Ordering::Relaxed)
    }

    fn retain(&self, bytes: usize) -> bool {
        self.retained
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |retained| {
                retained
                    .checked_add(bytes)
                    .filter(|retained| *retained <= self.memory_limit)
            })
            .is_ok()
    }

    fn release(&self, bytes: usize) {
        let previous = self.retained.fetch_sub(bytes, Ordering::Relaxed);
        debug_assert!(bytes <= previous);
    }

    pub fn owns(&self, path: &Path) -> Result<bool, EngineError> {
        if !self.created.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let Some(name) = path.file_name() else {
            return Ok(false);
        };
        let Some(owned) = self.path.file_name() else {
            return Ok(false);
        };
        if !paths_equal(Path::new(name), Path::new(owned)) {
            return Ok(false);
        }
        let candidate = fs::canonicalize(path).map_err(|error| disk(error.into()))?;
        let owned = fs::canonicalize(&self.path).map_err(|error| disk(error.into()))?;
        Ok(paths_equal(&candidate, &owned))
    }

    pub fn new(context: &Context, source: &Path) -> Result<Arc<Self>, EngineError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let configured = context
            .env("TMP")
            .or_else(|| context.env("TEMP"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let system = std::env::temp_dir();
        let parent = if configured.starts_with(source) && !system.starts_with(source) {
            system
        } else {
            configured
        };
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| EngineError::new(error.to_string()))?
            .as_nanos();
        Ok(Arc::new(Self {
            path: parent.join(format!(
                "native-pwsh-listing-{}-{nonce}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )),
            created: std::sync::atomic::AtomicBool::new(false),
            retained: AtomicUsize::new(0),
            memory_limit: context.limits.max_output_bytes / 2,
        }))
    }

    fn prepare(&self) -> Result<(), EngineError> {
        if !self.created.load(Ordering::Relaxed) {
            if !self.path.is_absolute() {
                return Err(EngineError::new(
                    "filesystem listing spill: temporary directory must be absolute",
                ));
            }
            fs::create_dir(&self.path).map_err(|error| disk(error.into()))?;
            self.created.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<(), EngineError> {
        if self.created.load(Ordering::Relaxed) {
            fs::remove_dir(&self.path).map_err(|error| disk(error.into()))?;
            self.created.store(false, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if self.created.load(Ordering::Relaxed) {
            if let Err(error) = fs::remove_dir(&self.path) {
                eprintln!(
                    "filesystem listing spill workspace cleanup '{}': {error}",
                    self.path.display()
                );
            }
        }
    }
}

/// Each file owns its unique path, never a shared directory or wildcard.
pub(super) struct Run {
    path: PathBuf,
    offset: u64,
    limit: usize,
    reader: Option<BufReader<fs::File>>,
    _workspace: Arc<Workspace>,
}

impl Run {
    fn create(
        context: &Context,
        limit: usize,
        workspace: &Arc<Workspace>,
    ) -> Result<(Self, fs::File), EngineError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        context.check_cancelled()?;
        workspace.prepare()?;
        for _ in 0..32 {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| EngineError::new(error.to_string()))?
                .as_nanos();
            let path = workspace.path.join(format!(
                "native-pwsh-listing-{}-{nonce}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            offset: 0,
                            limit,
                            reader: None,
                            _workspace: workspace.clone(),
                        },
                        file,
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(disk(error.into())),
            }
        }
        Err(EngineError::new(
            "filesystem listing spill: unique temporary file allocation failed",
        ))
    }

    pub fn next(&mut self, context: &Context) -> Result<Option<Row>, EngineError> {
        context.check_cancelled()?;
        if self.reader.is_none() {
            let mut file = fs::File::open(&self.path).map_err(|error| disk(error.into()))?;
            file.seek(SeekFrom::Start(self.offset))
                .map_err(|error| disk(error.into()))?;
            self.reader = Some(BufReader::with_capacity(4096, file));
        }
        let reader = self.reader.as_mut().expect("opened spill cursor");
        let row = Row::read(reader, self.limit).map_err(disk)?;
        self.offset = reader
            .stream_position()
            .map_err(|error| disk(error.into()))?;
        Ok(row)
    }

    pub fn remove(mut self) -> Result<(), EngineError> {
        self.reader = None;
        fs::remove_file(&self.path).map_err(|error| disk(error.into()))?;
        Ok(())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.reader = None;
        if let Err(error) = fs::remove_file(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!(
                    "filesystem listing spill cleanup '{}': {error}",
                    self.path.display()
                );
            }
        }
    }
}

pub(super) struct MemoryCursor {
    rows: std::vec::IntoIter<Row>,
    retained: usize,
    workspace: Arc<Workspace>,
}

impl MemoryCursor {
    fn next(&mut self) -> Option<Row> {
        let row = self.rows.next()?;
        let bytes = row.bytes();
        self.retained -= bytes;
        self.workspace.release(bytes);
        Some(row)
    }
}

impl Drop for MemoryCursor {
    fn drop(&mut self) {
        self.workspace.release(self.retained);
    }
}

pub(super) enum Cursor {
    Empty,
    Memory(MemoryCursor),
    Disk(Run),
}

impl Cursor {
    pub fn next(&mut self, context: &Context) -> Result<Option<Row>, EngineError> {
        context.check_cancelled()?;
        let next = match self {
            Self::Empty => Ok(None),
            Self::Memory(rows) => Ok(rows.next()),
            Self::Disk(run) => run.next(context),
        }?;
        if next.is_none() {
            if let Self::Disk(run) = std::mem::replace(self, Self::Empty) {
                run.remove()?;
            }
        } else if matches!(self, Self::Memory(rows) if rows.rows.len() == 0) {
            *self = Self::Empty;
        }
        Ok(next)
    }

    pub fn suspend(&mut self) {
        if let Self::Disk(run) = self {
            run.reader = None;
        }
    }

    pub fn spill_remaining(
        &mut self,
        context: &Context,
        limit: usize,
        workspace: &Arc<Workspace>,
    ) -> Result<(), EngineError> {
        if let Self::Memory(rows) = self {
            let (run, file) = Run::create(context, limit, workspace)?;
            let mut file = BufWriter::with_capacity(4096, file);
            while let Some(row) = rows.next() {
                context.check_cancelled()?;
                row.write(&mut file).map_err(disk)?;
            }
            file.flush().map_err(|error| disk(error.into()))?;
            *self = Self::Disk(run);
        }
        self.suspend();
        Ok(())
    }
}

/// Binary carry merges bound both open files and in-memory merge heads to two,
/// rather than one open reader/head per chunk in a wide directory.
pub(super) struct Sorter {
    rows: Vec<Row>,
    bytes: usize,
    limit: usize,
    discovery: bool,
    runs: Vec<Option<Run>>,
    workspace: Arc<Workspace>,
}

#[cfg(test)]
#[path = "spill_tests.rs"]
mod tests;

impl Sorter {
    pub fn new(limit: usize, discovery: bool, workspace: Arc<Workspace>) -> Self {
        Self {
            rows: Vec::new(),
            bytes: 0,
            limit,
            discovery,
            runs: Vec::new(),
            workspace,
        }
    }

    pub fn push(&mut self, row: Row, context: &Context) -> Result<(), EngineError> {
        context.check_cancelled()?;
        let bytes = row.bytes();
        if bytes > self.limit {
            return Err(EngineError::new(
                "filesystem listing entry exceeds live sort byte budget",
            ));
        }
        if bytes > self.limit.saturating_sub(self.bytes) {
            self.flush(context)?;
        }
        self.bytes += bytes;
        self.rows.push(row);
        Ok(())
    }

    fn merge(&self, left: Run, right: Run, context: &Context) -> Result<Run, EngineError> {
        let (output, writer) = Run::create(context, self.limit, &self.workspace)?;
        let mut writer = BufWriter::with_capacity(4096, writer);
        let mut a = BufReader::with_capacity(
            4096,
            fs::File::open(&left.path).map_err(|error| disk(error.into()))?,
        );
        let mut b = BufReader::with_capacity(
            4096,
            fs::File::open(&right.path).map_err(|error| disk(error.into()))?,
        );
        let mut x = Row::read(&mut a, self.limit).map_err(disk)?;
        let mut y = Row::read(&mut b, self.limit).map_err(disk)?;
        while x.is_some() || y.is_some() {
            context.check_cancelled()?;
            let take_left = match (&x, &y) {
                (Some(x), Some(y)) => x.compare(y, self.discovery).is_le(),
                (Some(_), None) => true,
                _ => false,
            };
            if take_left {
                x.take()
                    .expect("left merge head")
                    .write(&mut writer)
                    .map_err(disk)?;
                x = Row::read(&mut a, self.limit).map_err(disk)?;
            } else {
                y.take()
                    .expect("right merge head")
                    .write(&mut writer)
                    .map_err(disk)?;
                y = Row::read(&mut b, self.limit).map_err(disk)?;
            }
        }
        writer.flush().map_err(|error| disk(error.into()))?;
        drop((a, b, writer));
        left.remove()?;
        right.remove()?;
        Ok(output)
    }

    fn flush(&mut self, context: &Context) -> Result<(), EngineError> {
        if self.rows.is_empty() {
            return Ok(());
        }
        self.rows
            .sort_unstable_by(|a, b| a.compare(b, self.discovery));
        let (mut run, writer) = Run::create(context, self.limit, &self.workspace)?;
        let mut writer = BufWriter::with_capacity(4096, writer);
        for row in self.rows.drain(..) {
            context.check_cancelled()?;
            row.write(&mut writer).map_err(disk)?;
        }
        writer.flush().map_err(|error| disk(error.into()))?;
        drop(writer);
        self.bytes = 0;
        let mut level = 0;
        loop {
            if level == self.runs.len() {
                self.runs.push(None);
            }
            if let Some(previous) = self.runs[level].take() {
                run = self.merge(previous, run, context)?;
                level += 1;
            } else {
                self.runs[level] = Some(run);
                break;
            }
        }
        Ok(())
    }

    pub fn finish(mut self, context: &Context) -> Result<Cursor, EngineError> {
        context.check_cancelled()?;
        if self.runs.is_empty() {
            if self.rows.is_empty() {
                return Ok(Cursor::Empty);
            }
            self.rows
                .sort_unstable_by(|a, b| a.compare(b, self.discovery));
            let retained = self
                .rows
                .capacity()
                .checked_mul(std::mem::size_of::<Row>())
                .and_then(|allocation| allocation.checked_add(self.bytes))
                .ok_or_else(|| EngineError::new("filesystem cursor memory size overflow"))?;
            if self.workspace.retain(retained) {
                return Ok(Cursor::Memory(MemoryCursor {
                    rows: self.rows.into_iter(),
                    retained,
                    workspace: self.workspace,
                }));
            }
        }
        self.flush(context)?;
        let mut result = None;
        for index in 0..self.runs.len() {
            if let Some(run) = self.runs[index].take() {
                result = Some(match result {
                    None => run,
                    Some(previous) => self.merge(previous, run, context)?,
                });
            }
        }
        Ok(Cursor::Disk(result.expect("nonempty external sort")))
    }
}
