//! Prepared, pinned queue transitions. Only matching PCM16 RIFF/WAVE sources
//! enter the native gapless path; other media use ordinary EOS navigation.
use super::{Library, Result, identity, queued_source};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueToken {
    pub id: i64,
    pub epoch: i64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveSpec {
    pub rate: u32,
    pub channels: u16,
    pub frames: u64,
    pub data_offset: u64,
}
impl WaveSpec {
    pub fn read(file: &File) -> Option<Self> {
        let length = file.metadata().ok()?.len();
        let mut header = [0u8; 12];
        file.read_exact_at(&mut header, 0).ok()?;
        if &header[..4] != b"RIFF"
            || &header[8..] != b"WAVE"
            || u32::from_le_bytes(header[4..8].try_into().ok()?) as u64 + 8 != length
        {
            return None;
        }
        let mut offset = 12u64;
        let mut format = None;
        for _ in 0..128 {
            if offset > 1024 * 1024 {
                return None;
            }
            let mut chunk = [0u8; 8];
            file.read_exact_at(&mut chunk, offset).ok()?;
            let size = u32::from_le_bytes(chunk[4..].try_into().ok()?) as u64;
            let start = offset.checked_add(8)?;
            let end = start.checked_add(size)?;
            if end > length {
                return None;
            }
            if &chunk[..4] == b"fmt " {
                if size != 16 || format.is_some() {
                    return None;
                }
                let mut fields = [0u8; 16];
                file.read_exact_at(&mut fields, start).ok()?;
                let encoding = u16::from_le_bytes(fields[..2].try_into().ok()?);
                let channels = u16::from_le_bytes(fields[2..4].try_into().ok()?);
                let rate = u32::from_le_bytes(fields[4..8].try_into().ok()?);
                let byte_rate = u32::from_le_bytes(fields[8..12].try_into().ok()?);
                let align = u16::from_le_bytes(fields[12..14].try_into().ok()?);
                let bits = u16::from_le_bytes(fields[14..16].try_into().ok()?);
                if encoding != 1
                    || bits != 16
                    || !(1..=2).contains(&channels)
                    || !(8000..=192000).contains(&rate)
                    || align != channels * 2
                    || byte_rate != rate * u32::from(align)
                {
                    return None;
                }
                format = Some((rate, channels, align));
            } else if &chunk[..4] == b"data" {
                let (rate, channels, align) = format?;
                if size == 0 || !size.is_multiple_of(u64::from(align)) {
                    return None;
                }
                return Some(Self {
                    rate,
                    channels,
                    frames: size / u64::from(align),
                    data_offset: start,
                });
            }
            offset = end.checked_add(size % 2)?;
        }
        None
    }
}

pub struct PreparedGapless {
    pub from: QueueToken,
    pub target: i64,
    pub path: PathBuf,
    pub file: File,
    connection: Connection,
    current_identity: String,
    target_identity: String,
    pub source_duration: Duration,
    pub target_duration: Duration,
}
impl PreparedGapless {
    /// Recheck the live queue lease and both file versions without waiting for
    /// another writer. Busy/error outcomes leave normal EOS handling available.
    pub fn revalidate(&mut self) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_transition(&transaction, self.from, self.target)?;
        let (_, current) = queued_source(&transaction, self.from.id)?;
        let (_, next) = queued_source(&transaction, self.target)?;
        if identity(&current.metadata()?) != self.current_identity
            || identity(&next.metadata()?) != self.target_identity
            || identity(&self.file.metadata()?) != self.target_identity
        {
            return Err("Prepared gapless source changed".into());
        }
        transaction.commit()?;
        Ok(())
    }
}
impl Library {
    pub fn prepare_gapless(&self, from: QueueToken) -> Result<Option<PreparedGapless>> {
        let Some(target) = self.next_queued(from.id)? else {
            return Ok(None);
        };
        validate_transition(&self.connection, from, target)?;
        let (_, current) = queued_source(&self.connection, from.id)?;
        let (path, file) = queued_source(&self.connection, target)?;
        let Some(a) = WaveSpec::read(&current) else {
            return Ok(None);
        };
        let Some(b) = WaveSpec::read(&file) else {
            return Ok(None);
        };
        if a.frames < u64::from(a.rate) / 2 || b.frames < u64::from(b.rate) / 2 {
            return Ok(None);
        }
        if a.rate != b.rate || a.channels != b.channels {
            return Ok(None);
        }
        let database = self
            .connection
            .path()
            .ok_or("Gapless requires a persistent library")?;
        let connection = Connection::open_with_flags(
            database,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::ZERO)?;
        Ok(Some(PreparedGapless {
            from,
            target,
            path,
            current_identity: identity(&current.metadata()?),
            target_identity: identity(&file.metadata()?),
            source_duration: Duration::from_secs_f64(a.frames as f64 / f64::from(a.rate)),
            target_duration: Duration::from_secs_f64(b.frames as f64 / f64::from(b.rate)),
            file,
            connection,
        }))
    }
    /// Ordinary EOF fallback uses the same current-session lease as handover.
    pub fn open_next_queued_session(
        &mut self,
        from: QueueToken,
    ) -> Result<Option<super::QueuedSource>> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (cursor,epoch):(Option<i64>,i64)=transaction.query_row("SELECT s.cursor,e.epoch FROM queue_state s CROSS JOIN queue_session e WHERE s.singleton=1 AND e.singleton=1",[],|row|Ok((row.get(0)?,row.get(1)?)))?;
        if cursor != Some(from.id) || epoch != from.epoch {
            return Err("Automatic queue playback session changed".into());
        }
        let target: Option<i64> = transaction.query_row(
            "SELECT min(id) FROM queue_items WHERE id>?1",
            [from.id],
            |row| row.get(0),
        )?;
        let Some(target) = target else {
            return Ok(None);
        };
        let (path, file) = queued_source(&transaction, target)?;
        transaction.execute(
            "UPDATE queue_state SET cursor=?1 WHERE singleton=1",
            [target],
        )?;
        let epoch = transaction.query_row(
            "SELECT epoch FROM queue_session WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(Some(super::QueuedSource {
            id: target,
            session_epoch: epoch,
            path,
            file,
        }))
    }
    /// Commit only after the new stream reaches the sink and its StreamStart
    /// group has been observed. A cancelled preparation never advances cursor.
    pub fn commit_gapless(&mut self, from: QueueToken, target: i64) -> Result<i64> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_transition(&transaction, from, target)?;
        let _ = queued_source(&transaction, target)?;
        transaction.execute(
            "UPDATE queue_state SET cursor=?1 WHERE singleton=1",
            [target],
        )?;
        let epoch = transaction.query_row(
            "SELECT epoch FROM queue_session WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(epoch)
    }
}
fn validate_transition(connection: &Connection, from: QueueToken, target: i64) -> Result<()> {
    let (cursor,epoch):(Option<i64>,i64) = connection.query_row(
        "SELECT s.cursor,e.epoch FROM queue_state s CROSS JOIN queue_session e WHERE s.singleton=1 AND e.singleton=1",
        [], |row|Ok((row.get(0)?,row.get(1)?)))?;
    let next: Option<i64> = connection.query_row(
        "SELECT min(id) FROM queue_items WHERE id>?1",
        params![from.id],
        |row| row.get(0),
    )?;
    if cursor != Some(from.id) || epoch != from.epoch || next != Some(target) {
        return Err("Prepared queue transition is stale".into());
    }
    Ok(())
}
