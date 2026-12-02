use super::*;

impl OperationStore {
    /// Allocate a durable retry key without creating a filesystem operation.
    /// Persist this key with queued work. Retention can expire unused old keys.
    pub fn issue_request_key(&mut self) -> Result<IssuedRequestKey> {
        self.writable()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (epoch, issued): (Vec<u8>, i64) = transaction.query_row(
            "SELECT epoch,issued FROM request_epoch WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let epoch: [u8; 8] = epoch.try_into().map_err(|_| Error::InvalidRequestKey)?;
        let mut sequence = issued;
        let key = loop {
            sequence = sequence.checked_add(1).ok_or(Error::Capacity)?;
            let key = IssuedRequestKey { epoch, sequence };
            let occupied: bool=transaction.query_row("SELECT EXISTS(SELECT 1 FROM operations WHERE request_key=?1 UNION ALL SELECT 1 FROM archived_legacy WHERE request_key=?1)",[key.to_bytes().as_slice()],|row| row.get(0))?;
            if !occupied {
                break key;
            }
        };
        transaction.execute(
            "UPDATE request_epoch SET issued=?1 WHERE singleton=1",
            [sequence],
        )?;
        transaction.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(key)
    }

    pub fn create_issued(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
    ) -> Result<CreateResult> {
        self.create_internal(key.to_bytes(), intent, Some(key), None, None)
    }

    /// Explicitly retire terminal rows outside the newest requested history.
    /// Legacy keys retain permanent bounded tombstones. Issued keys are covered
    /// by a monotonic expiration floor, including unused keys below that floor.
    /// Active and uncertain records retain all their history and evidence.
    pub fn retain_terminal(&mut self, policy: TerminalRetention) -> Result<RetentionReport> {
        let (report, sidecars) = self.retain_terminal_with_sidecars(policy)?;
        for proof in sidecars {
            let _ = crate::move_tree_retirement::cleanup_seal(&self._directory, &proof);
        }
        if self.schema_version >= 19 {
            let _ = crate::superseded_retirement::drain(&self._directory, &mut self.connection);
        }
        Ok(report)
    }
    pub(crate) fn retain_terminal_with_sidecars(
        &mut self,
        policy: TerminalRetention,
    ) -> Result<(RetentionReport, Vec<crate::TreeRetirementEvidence>)> {
        self.writable()?;
        if policy.keep_recent > MAX_OPERATIONS {
            return Err(Error::InvalidRetention);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Preserve the latest witness while its root is visible. Dropping that
        // child first would make a retained root offer an earlier direction.
        let held_copy_clause = if self.schema_version >= 21 {
            "AND id NOT IN (SELECT root_id FROM held_copy_undo UNION SELECT head_id FROM held_copy_undo)"
        } else {
            ""
        };
        let batch_clause = if self.schema_version >= 22 {
            "AND id NOT IN (SELECT root_id FROM rename_batch_roots UNION SELECT operation_id FROM rename_batch_members WHERE operation_id IS NOT NULL)"
        } else {
            ""
        };
        let sql = format!(
            "WITH recent AS (
                SELECT id FROM operations WHERE {RETAINABLE_TERMINAL}
                ORDER BY id DESC LIMIT ?1
             ), pending_links AS (
                SELECT root_id,previous_id FROM namespace_reversal_link
                WHERE operation_id IN (SELECT id FROM operations WHERE NOT {RETAINABLE_TERMINAL})
             ), latest_reversals AS (
                SELECT max(operations.id) AS id FROM operations JOIN namespace_reversal_link
                ON operations.id=namespace_reversal_link.operation_id
                WHERE state=4 AND effect=2
                AND root_id IN (SELECT id FROM operations)
                GROUP BY root_id
             )
             SELECT id,issued_sequence FROM operations WHERE {RETAINABLE_TERMINAL}
             AND id NOT IN (SELECT id FROM recent)
             AND id NOT IN (SELECT root_id FROM pending_links UNION SELECT previous_id FROM pending_links)
             AND id NOT IN (SELECT root_id FROM namespace_reversal_link WHERE operation_id IN (SELECT id FROM recent))
             AND id NOT IN (SELECT id FROM latest_reversals)
             {held_copy_clause}
             {batch_clause}
             ORDER BY id DESC LIMIT 4096"
        );
        let mut statement = transaction.prepare(&sql)?;
        let mut candidates = statement
            .query_map([policy.keep_recent as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        if self.schema_version >= 22 {
            // A whole terminal envelope is the minimum retention unit. A
            // recent, pending or independently reversed member preserves it.
            let sql=format!("WITH recent AS (SELECT id FROM operations WHERE {RETAINABLE_TERMINAL} ORDER BY id DESC LIMIT ?1)
                SELECT r.root_id FROM rename_batch_roots r JOIN operations o ON o.id=r.root_id
                WHERE {RETAINABLE_TERMINAL}
                AND NOT EXISTS(SELECT 1 FROM rename_batch_members m JOIN operations o ON o.id=m.operation_id WHERE m.root_id=r.root_id AND NOT {RETAINABLE_TERMINAL})
                AND NOT EXISTS(SELECT 1 FROM recent WHERE id=r.root_id OR id IN(SELECT operation_id FROM rename_batch_members WHERE root_id=r.root_id))
                AND NOT EXISTS(SELECT 1 FROM namespace_reversal_link l WHERE l.root_id=r.root_id OR l.root_id IN(SELECT operation_id FROM rename_batch_members WHERE root_id=r.root_id))
                ORDER BY r.root_id DESC");
            let mut roots = transaction
                .prepare(&sql)?
                .query_map([policy.keep_recent as i64], |r| r.get::<_, i64>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if self.schema_version >= 24 {
                let family = transaction
                    .prepare("SELECT root_id,original_root FROM rename_batch_family")?
                    .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let partial=transaction.prepare("SELECT i.original_root
                    FROM rename_batch_inverse_roots i
                    LEFT JOIN rename_batch_inverse_slots s ON s.attempt_id=i.attempt_id
                    LEFT JOIN rename_batch_members m ON m.root_id=s.attempt_id AND m.ordinal=s.ordinal
                    LEFT JOIN operations o ON o.id=m.operation_id
                    LEFT JOIN namespace_reversal_proof p ON p.operation_id=o.id
                    WHERE i.generation=(SELECT max(latest.generation) FROM rename_batch_inverse_roots latest WHERE latest.original_root=i.original_root)
                    GROUP BY i.original_root
                    HAVING count(DISTINCT CASE WHEN o.state=4 AND o.effect=2 AND p.operation_id IS NOT NULL THEN s.original_ordinal END)>0
                    AND count(DISTINCT CASE WHEN o.state=4 AND o.effect=2 AND p.operation_id IS NOT NULL THEN s.original_ordinal END)<(
                      SELECT count(*) FROM rename_batch_members original
                      JOIN operations forward ON forward.id=original.operation_id
                      JOIN namespace_reversal_proof witness ON witness.operation_id=forward.id
                      WHERE original.root_id=i.original_root AND forward.state=4 AND forward.effect=2)")?.query_map([],|r|r.get::<_,i64>(0))?.collect::<std::result::Result<std::collections::HashSet<_>,_>>()?;
                let eligible = roots
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>();
                roots.retain(|root| {
                    let Some((_, original)) = family.iter().find(|(id, _)| id == root) else {
                        return false;
                    };
                    !partial.contains(original)
                        && family
                            .iter()
                            .filter(|(_, logical)| logical == original)
                            .all(|(member, _)| eligible.contains(member))
                });
            }
            // All family permits precede every deletion, including when an
            // older writer is concurrently attempting one-group retention.
            for root in &roots {
                transaction
                    .execute("INSERT INTO rename_batch_prune(root_id) VALUES(?1)", [root])?;
            }
            // Admission allocates every attempt after its original root.
            // Descending IDs release inverse FK bindings before the original.
            roots.sort_unstable_by(|a, b| b.cmp(a));
            for root in roots {
                let members=transaction.prepare("SELECT id,issued_sequence FROM operations WHERE id=?1 OR id IN(SELECT operation_id FROM rename_batch_members WHERE root_id=?1)")?.query_map([root],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Option<i64>>(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
                transaction.execute("DELETE FROM rename_batch_roots WHERE root_id=?1", [root])?;
                candidates.extend(members);
            }
        }
        let mut report = RetentionReport {
            archived_legacy: 0,
            expired_issued: 0,
            remaining_records: 0,
        };
        let mut expired = 0;
        let mut sidecars = Vec::new();
        for (id, sequence) in candidates {
            if self.schema_version >= 14
                && let Some(proof) =
                    crate::read_record(&transaction, crate::OperationId(id), self.schema_version)?
                        .and_then(|record| record.tree_retirement)
            {
                sidecars.push(proof);
            }
            if let Some(sequence) = sequence {
                expired = expired.max(sequence);
                report.expired_issued += 1;
            } else {
                transaction.execute(
                    "INSERT INTO archived_legacy(operation_id,request_key,kind,state,finished_at,kind_variant)
                     SELECT id,request_key,kind,state,updated_at,kind_variant FROM operations WHERE id=?1",
                    [id],
                )?;
                report.archived_legacy += 1;
            }
            transaction.execute("DELETE FROM copy_publication WHERE operation_id=?1", [id])?;
            transaction.execute("DELETE FROM sources WHERE operation_id=?1", [id])?;
            transaction.execute("DELETE FROM events WHERE operation_id=?1", [id])?;
            transaction.execute("DELETE FROM operations WHERE id=?1", [id])?;
        }
        if self.schema_version >= 22 {
            transaction.execute("DELETE FROM rename_batch_prune", [])?;
        }
        transaction.execute(
            "UPDATE request_epoch SET expired_through=max(expired_through,?1) WHERE singleton=1",
            [expired],
        )?;
        report.remaining_records =
            transaction.query_row("SELECT count(*) FROM operations", [], |row| {
                row.get::<_, i64>(0)
            })? as usize;
        transaction.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok((report, sidecars))
    }
}

pub(super) fn validate_issued(connection: &Connection, key: IssuedRequestKey) -> Result<()> {
    let (epoch, issued, expired): (Vec<u8>, i64, i64) = connection.query_row(
        "SELECT epoch,issued,expired_through FROM request_epoch WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if epoch.as_slice() != key.epoch || key.sequence > issued || key.sequence <= 0 {
        return Err(Error::InvalidRequestKey);
    }
    if key.sequence <= expired {
        return Err(Error::ExpiredRequest);
    }
    Ok(())
}

pub(super) fn reject_issued_as_legacy(connection: &Connection, raw: [u8; 16]) -> Result<()> {
    let Some(key) = IssuedRequestKey::from_bytes(raw) else {
        return Ok(());
    };
    let (epoch, issued, expired): (Vec<u8>, i64, i64) = connection.query_row(
        "SELECT epoch,issued,expired_through FROM request_epoch WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if epoch.as_slice() == key.epoch && key.sequence <= issued {
        return Err(if key.sequence <= expired {
            Error::ExpiredRequest
        } else {
            Error::RequestKeyConflict
        });
    }
    Ok(())
}

pub(super) fn read_archived(
    connection: &Connection,
    key: [u8; 16],
) -> Result<Option<ArchivedOperation>> {
    Ok(connection
        .query_row(
            "SELECT operation_id,coalesce(kind_variant,kind),state,finished_at
             FROM archived_legacy WHERE request_key=?1",
            [key.as_slice()],
            |row| {
                Ok(ArchivedOperation {
                    id: OperationId(row.get(0)?),
                    request_key: key,
                    kind: value(row.get(1)?, &OperationKind::ALL)?,
                    state: state(row.get(2)?)?,
                    finished_at: row.get(3)?,
                })
            },
        )
        .optional()?)
}
