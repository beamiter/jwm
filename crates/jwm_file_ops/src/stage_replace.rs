//! Explicit user-authorized replacement of a genuinely lost transfer stage.
use crate::{
    Error, OperationId, OperationKind, OperationRecord, OperationState, OperationStore,
    RestagingEvidence, Result, copy_staging, move_symlink, move_tree, read_history, read_record,
    sync_namespace, tree_copy,
};
use jwm_file_core::{
    FileIdentity, NamespaceObservation, RegularCopyCheckpoint, SymlinkMoveStage,
    TreeCopyStageCheckpoint,
};
use rusqlite::{Connection, TransactionBehavior, params, types::ValueRef};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};
const MAX_ATTEMPTS: u32 = 64;
const MAX_BYTES: usize = 32768;
#[derive(Clone, Debug)]
pub enum RestagingStage {
    Regular {
        source_parent: FileIdentity,
        stage: RegularCopyCheckpoint,
    },
    Tree {
        source: Option<NamespaceObservation>,
        stage: TreeCopyStageCheckpoint,
    },
    Symlink(SymlinkMoveStage),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestagingAttempt {
    pub ordinal: u32,
    pub old_generation: u32,
    pub new_generation: u32,
    pub gate_revision: u32,
    pub previous_state: OperationState,
    pub previous_wrapper: OsString,
    /// Versioned canonical snapshot of the old SQLite evidence rows. Historical
    /// snapshots are never interpreted as authority for a filesystem operation.
    pub evidence: Vec<u8>,
    pub replaced_at: i64,
}
pub(crate) fn generation(record: &OperationRecord) -> Result<u32> {
    if let Some(s) = &record.copy_staging {
        return Ok(s.generation);
    }
    if let Some(s) = &record.tree_copy {
        return Ok(s.generation);
    }
    if let Some(s) = &record.move_symlink {
        return Ok(s.generation);
    }
    Err(Error::InvalidIntent)
}
fn eligible(record: &OperationRecord) -> Result<()> {
    if !matches!(
        record.intent.kind,
        OperationKind::Copy | OperationKind::CopyTree | OperationKind::Move
    ) || !matches!(
        record.state,
        OperationState::Running | OperationState::Committing | OperationState::NeedsRecovery
    ) || record.lease_identity.is_none()
        || record.intent.sources.len() != 1
        || record.namespace_output.is_some()
        || record.recovery_resolution.is_some()
        || record.reversal_link.is_some()
        || record.reversal_evidence.is_some()
        || record.reversal_synced.is_some()
        || record.mutation_progress.move_retirement.is_some()
        || record.mutation_progress.move_hold_binding.is_some()
        || record.move_regular.is_some_and(|p| p.source_retired)
        || record.move_tree.is_some_and(|p| p.source_retired)
        || record
            .move_symlink
            .as_ref()
            .is_some_and(|p| p.source_retired)
        || record.held_restaging.is_some()
        || record.regular_retirement.is_some()
        || record.tree_retirement.is_some()
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}
fn wrapper(record: &OperationRecord) -> Result<&std::ffi::OsStr> {
    if let Some(s) = &record.copy_staging {
        return Ok(&s.stage.staging_name);
    }
    if let Some(s) = &record.tree_copy {
        return Ok(&s.stage.wrapper_name);
    }
    if let Some(s) = &record.move_symlink {
        return Ok(&s.stage.wrapper_name);
    }
    Err(Error::InvalidIntent)
}
fn validate_new(old: &OperationRecord, stage: &RestagingStage) -> Result<()> {
    match stage {
        RestagingStage::Regular {
            source_parent,
            stage,
        } => {
            let saved = old.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
            if !matches!(old.intent.kind, OperationKind::Copy | OperationKind::Move)
                || *source_parent != saved.source_parent
                || stage.source != saved.stage.source
                || stage.synced_bytes != 0
                || stage.staging_name == saved.stage.staging_name
            {
                return Err(Error::InvalidIntent);
            }
        }
        RestagingStage::Tree { source, stage } => {
            let saved = old.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
            if stage.source_parent != saved.stage.source_parent
                || stage.manifest != saved.stage.manifest
                || stage.entries != saved.stage.entries
                || stage.completed != 0
                || stage.candidate.is_some()
                || stage.member_regular.is_some()
                || stage.wrapper_name == saved.stage.wrapper_name
                || match old.intent.kind {
                    OperationKind::CopyTree => source.is_some() || old.move_tree.is_some(),
                    OperationKind::Move => old.move_tree.is_none_or(|p| Some(p.source) != *source),
                    _ => true,
                }
            {
                return Err(Error::InvalidIntent);
            }
        }
        RestagingStage::Symlink(stage) => {
            let saved = old.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
            if stage.evidence != saved.stage.evidence
                || stage.wrapper_name == saved.stage.wrapper_name
            {
                return Err(Error::InvalidIntent);
            }
        }
    }
    Ok(())
}
fn put(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    out.extend(
        u32::try_from(bytes.len())
            .map_err(|_| Error::Capacity)?
            .to_le_bytes(),
    );
    out.extend(bytes);
    if out.len() > MAX_BYTES {
        return Err(Error::Capacity);
    }
    Ok(())
}
fn snapshot(db: &Connection, id: OperationId, version: i64) -> Result<Vec<u8>> {
    let mut out = b"JWMSTG01".to_vec();
    out.extend(version.to_le_bytes());
    for table in [
        "operations",
        "copy_staging",
        "copy_publication",
        "copy_sync_receipt",
        "move_regular_transfer",
        "move_regular_retirement",
        "tree_copy_stage",
        "tree_copy_member_stage",
        "move_tree_transfer",
        "move_tree_retirement",
        "held_restaging",
        "move_symlink_transfer",
        "namespace_checkpoint",
        "move_hold_binding",
    ] {
        put(&mut out, table.as_bytes())?;
        let key = if table == "operations" {
            "id"
        } else {
            "operation_id"
        };
        let mut q = db.prepare(&format!("SELECT * FROM {table} WHERE {key}=?1"))?;
        let columns = q.column_count();
        out.extend((columns as u32).to_le_bytes());
        for name in q.column_names() {
            put(&mut out, name.as_bytes())?;
        }
        let mut rows = q.query([id.0])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            count += 1;
            if count > 64 {
                return Err(Error::Capacity);
            }
            out.push(1);
            for col in 0..columns {
                match row.get_ref(col)? {
                    ValueRef::Null => out.push(0),
                    ValueRef::Integer(n) => {
                        out.push(1);
                        out.extend(n.to_le_bytes());
                    }
                    ValueRef::Real(n) => {
                        out.push(2);
                        out.extend(n.to_le_bytes());
                    }
                    ValueRef::Text(b) => {
                        out.push(3);
                        put(&mut out, b)?;
                    }
                    ValueRef::Blob(b) => {
                        out.push(4);
                        put(&mut out, b)?;
                    }
                }
            }
            if out.len() > MAX_BYTES {
                return Err(Error::Capacity);
            }
        }
        out.push(0);
    }
    Ok(out)
}
pub(crate) fn read(db: &Connection, record: &OperationRecord) -> Result<Option<RestagingEvidence>> {
    let (count,max,last):(u32,u32,u32)=db.query_row("SELECT count(*),coalesce(max(ordinal),0),coalesce(max(new_generation),0) FROM restaging_attempt WHERE operation_id=?1",[record.id.0],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if count == 0 {
        return Ok(None);
    }
    if count > MAX_ATTEMPTS || count != max || generation(record)? < last {
        return Err(Error::InvalidIntent);
    }
    Ok(Some(RestagingEvidence {
        attempts: count,
        last_generation: last,
    }))
}
impl OperationStore {
    pub fn restaging_history(&self, id: OperationId) -> Result<Vec<RestagingAttempt>> {
        if self.schema_version < 18 {
            return Ok(vec![]);
        }
        let mut q=self.connection.prepare("SELECT ordinal,old_generation,new_generation,gate_revision,previous_state,previous_wrapper,evidence,replaced_at FROM restaging_attempt WHERE operation_id=?1 ORDER BY ordinal LIMIT 65")?;
        let rows = q
            .query_map([id.0], |r| {
                Ok(RestagingAttempt {
                    ordinal: r.get(0)?,
                    old_generation: r.get(1)?,
                    new_generation: r.get(2)?,
                    gate_revision: r.get(3)?,
                    previous_state: crate::state(r.get(4)?)?,
                    previous_wrapper: OsString::from_vec(r.get(5)?),
                    evidence: r.get(6)?,
                    replaced_at: r.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.len() > MAX_ATTEMPTS as usize
            || rows.iter().any(|row| row.evidence.len() > MAX_BYTES)
        {
            return Err(Error::InvalidIntent);
        }
        Ok(rows)
    }
    pub(crate) fn replace_missing_stage(
        &mut self,
        approved: &OperationRecord,
        stage: RestagingStage,
    ) -> Result<OperationRecord> {
        self.replace_stage_inner(approved, stage, None)
    }
    pub(crate) fn replace_missing_held_stage(
        &mut self,
        approved: &OperationRecord,
        stage: RestagingStage,
        held: crate::HeldRestagingEvidence,
    ) -> Result<OperationRecord> {
        self.replace_stage_inner(approved, stage, Some(held))
    }
    fn replace_stage_inner(
        &mut self,
        approved: &OperationRecord,
        stage: RestagingStage,
        held: Option<crate::HeldRestagingEvidence>,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let version = self.schema_version;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, version)?.ok_or(Error::NotFound)?;
        if &current != approved {
            return Err(Error::StaleRevision);
        }
        if let Some(marker) = &held {
            crate::held_restage::validate_install(&current, marker)?;
            let mut eligible_view = current.clone();
            eligible_view.mutation_progress.move_retirement = None;
            eligible_view.mutation_progress.move_hold_binding = None;
            eligible_view.regular_retirement = None;
            eligible_view.tree_retirement = None;
            eligible_view.held_restaging = None;
            eligible(&eligible_view)?;
        } else {
            eligible(&current)?;
        }
        validate_new(&current, &stage)?;
        let old_generation = generation(&current)?;
        let new_generation = old_generation.checked_add(1).ok_or(Error::Capacity)?;
        let ordinal = current.restaging.as_ref().map_or(1, |p| p.attempts + 1);
        if ordinal > MAX_ATTEMPTS {
            return Err(Error::Capacity);
        }
        let history = read_history(&db, current.id)?;
        let gates: Vec<_> = history
            .iter()
            .filter(|e| e.state == OperationState::Committing)
            .collect();
        if gates.len() > 1 {
            return Err(Error::InvalidIntent);
        }
        let gate = gates.first().map_or(0, |e| e.revision);
        let bytes = snapshot(&db, current.id, version)?;
        db.execute("INSERT INTO restaging_attempt(operation_id,ordinal,old_generation,new_generation,gate_revision,previous_state,previous_wrapper,evidence,replaced_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,unixepoch())",params![current.id.0,ordinal,old_generation,new_generation,gate,current.state as i64,wrapper(&current)?.as_bytes(),bytes])?;
        if let Some(proof) = &current.tree_retirement {
            crate::superseded_retirement::enqueue(&db, current.id, ordinal, proof)?;
        }
        for table in [
            "copy_publication",
            "copy_staging",
            "tree_copy_stage",
            "move_symlink_transfer",
            "namespace_checkpoint",
            "move_hold_binding",
        ] {
            db.execute(
                &format!("DELETE FROM {table} WHERE operation_id=?1"),
                [current.id.0],
            )?;
        }
        let mut empty = current.clone();
        empty.copy_staging = None;
        empty.copy_sync = None;
        empty.tree_copy = None;
        empty.move_regular = None;
        empty.regular_retirement = None;
        empty.move_tree = None;
        empty.tree_retirement = None;
        empty.move_symlink = None;
        empty.held_restaging = None;
        empty.mutation_progress = Default::default();
        empty.state = OperationState::Committing;
        empty.revision = if gate == 0 { current.revision } else { gate };
        match stage {
            RestagingStage::Regular {
                source_parent,
                stage,
            } => {
                copy_staging::save(&db, &empty, source_parent, &stage)?;
                db.execute(
                    "UPDATE copy_staging SET generation=?2 WHERE operation_id=?1",
                    params![current.id.0, new_generation],
                )?;
                if current.intent.kind == OperationKind::Move {
                    db.execute("INSERT INTO move_regular_transfer(operation_id,gate_revision) VALUES(?1,?2)",params![current.id.0,gate])?;
                }
            }
            RestagingStage::Tree { source, stage } => {
                match source {
                    Some(source) => move_tree::save_stage(&db, &empty, source, &stage)?,
                    None => tree_copy::save_stage(&db, &empty, &stage)?,
                }
                db.execute("UPDATE tree_copy_stage SET generation=?2,gate_revision=?3 WHERE operation_id=?1",params![current.id.0,new_generation,if gate==0 {current.revision}else{gate}])?;
            }
            RestagingStage::Symlink(stage) => {
                move_symlink::save_stage(&db, &empty, &stage, None)?;
                db.execute("UPDATE move_symlink_transfer SET generation=?2,gate_revision=?3 WHERE operation_id=?1",params![current.id.0,new_generation,gate])?;
            }
        }
        if let Some(marker) = &held {
            crate::held_restage::write(&db, current.id, new_generation, marker)?;
        }
        let next = read_record(&db, current.id, version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}
