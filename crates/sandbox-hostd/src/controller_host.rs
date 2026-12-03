//! Durable command acceptance and one level-triggered reconciliation pass.
//! This is a child of `host`: it reuses storage/guest primitives, not the old
//! RPC-driven transition engine. No authority guard survives an await.
use super::*;
use crate::backend::RuntimeObservation;
use std::sync::atomic::Ordering;

impl Host {
    pub fn fork(&self) -> Result<Self> {
        Ok(Self {
            config: self.config.clone(),
            catalog: self.catalog.fork()?,
            storage: self.storage.clone(),
            images: self.images.clone(),
            runtimes: self.runtimes.clone(),
            gates: self.gates.clone(),
            network: self.network.clone(),
            cgroup_parent: self.cgroup_parent.clone(),
            closing: self.closing.clone(),
            authority: self.authority.clone(),
            derived_locks: self.derived_locks.clone(),
            #[cfg(test)]
            available_memory_bytes: self.available_memory_bytes,
            #[cfg(test)]
            network_allocation_hook: self.network_allocation_hook.clone(),
            #[cfg(test)]
            network_release_hook: self.network_release_hook.clone(),
            #[cfg(test)]
            sealed_publication_hook: self.sealed_publication_hook.clone(),
            #[cfg(test)]
            observation_timeout: self.observation_timeout,
        })
    }

    pub fn controller_keys(&self) -> Result<Vec<String>> {
        Ok(self
            .catalog
            .records::<SandboxRecord>("sandboxes")?
            .into_iter()
            .filter(|r| r.live() || r.pending_operation.is_some())
            .map(|r| r.id)
            .collect())
    }

    pub fn runtime_events(
        &self,
    ) -> Vec<tokio::sync::broadcast::Receiver<crate::backend::RuntimeExit>> {
        self.runtimes
            .offered()
            .into_iter()
            .filter_map(|kind| self.runtimes.get(kind).and_then(|r| r.subscribe_exits()))
            .collect()
    }

    pub fn guest_events(&self) -> tokio::sync::broadcast::Receiver<crate::guest::GuestFailure> {
        self.gates.subscribe_failures()
    }

    pub fn sandbox_for_incarnation(&self, incarnation: &str) -> Result<Option<String>> {
        Ok(self
            .catalog
            .records::<SandboxRecord>("sandboxes")?
            .into_iter()
            .find(|r| {
                r.runtime.as_ref().is_some_and(|v| v.id == incarnation)
                    || r.planned_runtime.as_deref() == Some(incarnation)
            })
            .map(|r| r.id))
    }

    /// Creation prepares an immutable reservation, then only commits Running.
    pub async fn create(&mut self, intent: Intent) -> Result<pb::Sandbox> {
        self.require_open()?;
        Self::validate_intent(&intent)?;
        let record = self.reserve_record(intent, true).await?;
        let op = operation_id("create", &record.id);
        self.accept_target("create", &record.id, &op, None)
    }

    pub async fn lifecycle(
        &mut self,
        action: &str,
        value: &str,
        request_id: &str,
        expected_revision: Option<u64>,
    ) -> Result<pb::Sandbox> {
        let op = if request_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            validate_id(request_id)?;
            request_id.to_owned()
        };
        self.accept_target(action, value, &op, expected_revision)
    }

    pub async fn delete(&mut self, value: &str) -> Result<()> {
        let record = self.find(value)?;
        if !record.live() {
            return Ok(());
        }
        self.accept_target(
            "delete",
            &record.id,
            &operation_id("delete", &record.id),
            None,
        )?;
        Ok(())
    }

    fn accept_target(
        &mut self,
        action: &str,
        value: &str,
        op: &str,
        expected_revision: Option<u64>,
    ) -> Result<pb::Sandbox> {
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        let mut record = self.find(value)?;
        self.migrate_record_locked(&mut record)?;
        let target = match action {
            "create" | "start" => DesiredExecution::Running,
            "pause" => DesiredExecution::Paused,
            "suspend" | "suspend-memory" => DesiredExecution::Suspended,
            "delete" => DesiredExecution::Deleted,
            _ => refuse!(Unimplemented, "unsupported lifecycle operation {action}"),
        };
        let changed = record.desired_execution != target
            || record.suspend_memory != (action == "suspend-memory");
        let existing = self.catalog.operation(op)?;
        let mut intent = json!({"action":action,"target":record.id,
            "expected_revision":expected_revision,
            "generation":existing.as_ref().map_or(record.generation + u64::from(changed), |v| v.generation)});
        if existing.as_ref().is_some_and(|old| old.generation == 0) {
            let original = self
                .catalog
                .operation_intent(op)?
                .context("accepted intent disappeared")?;
            require!(
                original["action"] == action
                    && original["target"] == record.id
                    && (matches!(action, "create" | "delete")
                        || original["expected_revision"].as_u64() == expected_revision),
                Aborted,
                "operation {op} was already accepted with a different intent"
            );
            intent = original;
        }
        if existing.is_some() {
            let Begin::Known(old) = self.catalog.begin_operation(op, &intent)? else {
                unreachable!()
            };
            return match old.state.as_str() {
                "pending" | "recovery_required" => Ok(self.sandbox_pb(&record)),
                _ => replay(*old),
            };
        }
        self.require_open()?;
        let precondition = (|| {
            if let Some(expected) = expected_revision {
                require!(
                    expected == record.revision,
                    Aborted,
                    "sandbox {} is at revision {}, not {expected}",
                    record.id,
                    record.revision
                );
            }
            require!(
                record.live() && record.desired_execution != DesiredExecution::Deleted,
                FailedPrecondition,
                "sandbox {} was deleted",
                record.id
            );
            require!(
                action != "start" || record.desired_execution != DesiredExecution::Reserved,
                FailedPrecondition,
                "start needs a previously created sandbox"
            );
            require!(
                action != "pause"
                    || matches!(
                        record.desired_execution,
                        DesiredExecution::Running | DesiredExecution::Paused
                    ),
                FailedPrecondition,
                "pause needs a running or paused desired execution"
            );
            if action == "suspend-memory" {
                require!(
                    self.runtime(record.runtime_kind)?.supports_memory(),
                    Unimplemented,
                    "memory suspension needs runtime firecracker"
                );
                require!(
                    record.runtime.is_some(),
                    FailedPrecondition,
                    "memory suspension needs a live incarnation"
                );
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = precondition {
            self.catalog.record_failed_operation(
                op,
                &intent,
                code_of(&error).as_str(),
                &format!("{error:#}"),
            )?;
            return Err(error);
        }
        // Admission is retryable, before accepting an operation. Pending plans
        // charge resources too, closing concurrent launch oversubscription.
        if target == DesiredExecution::Running && record.runtime.is_none() {
            self.require_offered(&record.spec, record.runtime_kind)?;
            self.admit_resources(&record)?;
            record
                .planned_runtime
                .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        }
        let previous = record.pending_operation.clone();
        record.generation += u64::from(changed);
        record.revision += 1;
        record.desired_execution = target;
        record.suspend_memory = action == "suspend-memory";
        record.pending_operation = Some(op.into());
        record.fence.get_or_insert_with(|| op.into());
        record.ready = false;
        record.ready_reason = "Accepted".into();
        record.controller_error = None;
        record.status_version += 1;
        record.update_time = now();
        record.ready_transition_time = record.update_time.clone();
        self.catalog.accept_desired(
            op,
            &intent,
            &record.id,
            &record,
            &owner(&record.id),
            &sandbox_pins(&record),
            previous.as_deref(),
        )?;
        self.gates.sync(&record);
        Ok(self.sandbox_pb(&record))
    }

    /// Infer legacy intent once. Recovery-required without a recorded lifecycle
    /// intent is conservative: preserve files, never invent a Running target.
    fn migrate_record(&self, record: &mut SandboxRecord) -> Result<()> {
        if record.desired_execution != DesiredExecution::Unspecified
            && record.launch_source != LaunchSource::Unspecified
        {
            return Ok(());
        }
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        *record = self.find(&record.id)?;
        self.migrate_record_locked(record)
    }

    /// The caller owns short catalog authority and has loaded the latest record.
    fn migrate_record_locked(&self, record: &mut SandboxRecord) -> Result<()> {
        let legacy = record.desired_execution == DesiredExecution::Unspecified;
        let source_missing = record.launch_source == LaunchSource::Unspecified;
        if !legacy && !source_missing {
            return Ok(());
        }
        if legacy {
            let pending = record
                .pending_operation
                .as_deref()
                .map(|id| self.catalog.operation(id))
                .transpose()?
                .flatten()
                .filter(|op| matches!(op.state.as_str(), "pending" | "recovery_required"));
            record.desired_execution = match pending.as_ref().map(|o| o.action.as_str()) {
                Some("delete") => DesiredExecution::Deleted,
                Some("create" | "start") => DesiredExecution::Running,
                Some("pause") => DesiredExecution::Paused,
                Some("suspend" | "suspend-memory") => DesiredExecution::Suspended,
                _ => match record.state.as_str() {
                    "running" | "creating" => DesiredExecution::Running,
                    "paused" => DesiredExecution::Paused,
                    "suspended" | "recovery_required" => DesiredExecution::Suspended,
                    "deleting" | "deleted" => DesiredExecution::Deleted,
                    _ => DesiredExecution::Reserved,
                },
            };
            record.suspend_memory = pending
                .as_ref()
                .is_some_and(|o| o.action == "suspend-memory");
            record.execution_started = record.runtime.is_some()
                || !matches!(record.state.as_str(), "reserved" | "deleted");
            record.generation = record.revision.max(1);
            record.revision = record.revision.max(1);
            record.ready = false;
            record.ready_reason = "Migrated".into();
        }
        if source_missing {
            record.launch_source = if !record.execution_started && record.runtime.is_none() {
                match &record.origin {
                    Some(origin) => LaunchSource::Checkpoint {
                        generation: self.snapshot_by_id(origin)?.generation,
                    },
                    None => LaunchSource::Image,
                }
            } else if record.runtime.is_none()
                && (record.state == "suspended"
                    || (record.prepared_generation.is_some()
                        && record.prepared_generation == record.checkpoint))
            {
                match &record.checkpoint {
                    Some(generation) => LaunchSource::Checkpoint {
                        generation: generation.clone(),
                    },
                    None => LaunchSource::Current,
                }
            } else {
                LaunchSource::Current
            };
        }
        self.catalog.put_record_and_pins(
            "sandboxes",
            &record.id,
            record,
            &owner(&record.id),
            &sandbox_pins(record),
        )?;
        Ok(())
    }

    pub(super) fn current(&self, record: &SandboxRecord) -> Result<()> {
        let latest: SandboxRecord = self
            .catalog
            .record("sandboxes", &record.id)?
            .context("sandbox disappeared during reconciliation")?;
        require!(
            latest.generation == record.generation && latest.revision == record.revision,
            Aborted,
            "reconciliation of {} revision {} was superseded by revision {}",
            record.id,
            record.revision,
            latest.revision
        );
        Ok(())
    }

    /// Linearization point for a lifecycle writer attempt. Preparation retains
    /// launch provenance; this FULL commit consumes it and advances the epoch.
    /// The caller invokes the writer API immediately afterward, without another
    /// pre-effect abort that could consume an unattempted sealed source.
    pub(super) fn writer_attempt(&self, record: &mut SandboxRecord) -> Result<()> {
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        self.current(record)?;
        let mut attempt = record.clone();
        attempt.execution_started = true;
        attempt.launch_source = LaunchSource::Current;
        attempt.prepared_generation = None;
        attempt.write_epoch += 1;
        let committed = self.merge_status(&attempt)?;
        self.catalog.commit_writer_attempt(
            "sandboxes",
            &committed.id,
            &committed,
            &owner(&committed.id),
            &sandbox_pins(&committed),
        )?;
        self.gates.sync(&committed);
        *record = committed;
        Ok(())
    }

    fn progress(&self, record: &mut SandboxRecord) -> Result<()> {
        self.save(record)?;
        self.current(record)?;
        *record = self.find(&record.id)?;
        Ok(())
    }

    /// Exactly one pass. A caller serializes passes and legacy snapshot effects
    /// by sandbox ID. Errors publish unsatisfied status and preserve intent.
    pub async fn reconcile(&mut self, id: &str) -> Result<()> {
        if self.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut record = self.find(id)?;
        self.migrate_record(&mut record)?;
        // Notifications are lossy/stale hints. A retained terminal tombstone
        // must never pass through `deleting` again or reserve its old name
        // after another sandbox has legitimately reused that name.
        if record.desired_execution == DesiredExecution::Deleted
            && record.state == "deleted"
            && record.pending_operation.is_none()
        {
            return Ok(());
        }
        let result = self.reconcile_record(&mut record).await;
        if let Err(error) = &result {
            self.save_reconcile_diagnostic(&record, error)?;
        }
        result
    }

    /// Diagnostics start from committed authority, never a failed transition's
    /// staged caller. A stale incarnation/source cannot diagnose its replacement.
    fn save_reconcile_diagnostic(
        &self,
        failed: &SandboxRecord,
        error: &anyhow::Error,
    ) -> Result<()> {
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        let mut latest = self.find(&failed.id)?;
        if latest.generation != failed.generation
            || latest.revision != failed.revision
            || latest.write_epoch != failed.write_epoch
            || latest.launch_source != failed.launch_source
            || latest.working.as_ref().map(|w| (&w.id, &w.uuid))
                != failed.working.as_ref().map(|w| (&w.id, &w.uuid))
            || latest.planned_working != failed.planned_working
            || latest.runtime != failed.runtime
            || latest.planned_runtime != failed.planned_runtime
            || latest.checkpoint != failed.checkpoint
        {
            return Ok(());
        }
        latest.ready = false;
        latest.controller_error = Some(format!("{error:#}"));
        latest.error = latest.controller_error.clone();
        latest.observed_generation = latest.generation;
        latest.observed_at = now();
        latest.ready_reason = match failed.ready_reason.as_str() {
            "" | "Accepted" | "GuestReady" | "Launching" | "Reserved" | "Paused" | "Suspended" => {
                "ReconcileError".into()
            }
            reason => reason.into(),
        };
        if matches!(
            failed.state.as_str(),
            "unknown" | "unsatisfied" | "recovery_required"
        ) || (latest.runtime.is_some() && matches!(failed.state.as_str(), "running" | "paused"))
        {
            latest.state = failed.state.clone();
        }
        let diagnostic = self.merge_status(&latest)?;
        self.catalog.put_record_and_pins(
            "sandboxes",
            &diagnostic.id,
            &diagnostic,
            &owner(&diagnostic.id),
            &sandbox_pins(&diagnostic),
        )?;
        self.gates.sync(&diagnostic);
        Ok(())
    }

    async fn reconcile_record(&mut self, record: &mut SandboxRecord) -> Result<()> {
        self.current(record)?;
        if !matches!(
            record.desired_execution,
            DesiredExecution::Deleted | DesiredExecution::Reserved
        ) {
            self.resolve_record_disk(record).await?;
            self.current(record)?;
        }
        let incarnation = record
            .runtime
            .as_ref()
            .map(|r| r.id.clone())
            .or_else(|| record.planned_runtime.clone());
        let observation = match &incarnation {
            Some(id) => self.observe_runtime(record.runtime_kind, id).await,
            None => Ok(RuntimeObservation::Absent),
        };
        let observation = match observation {
            Ok(observation) => observation,
            Err(error) => {
                record.ready_reason = "ObservationUnknown".into();
                record.state = "unknown".into();
                return Err(error);
            }
        };
        self.current(record)?;
        record.observed_generation = record.generation;
        record.observed_at = now();
        match observation {
            RuntimeObservation::Unknown { reason } => {
                record.ready = false;
                record.ready_reason = "ObservationUnknown".into();
                record.state = "unknown".into();
                refuse!(Unavailable, "runtime observation is uncertain: {reason}");
            }
            RuntimeObservation::IdentityMismatch { reason } => {
                record.ready = false;
                record.ready_reason = "RuntimeIdentityMismatch".into();
                record.state = "unknown".into();
                refuse!(FailedPrecondition, "runtime identity mismatch: {reason}");
            }
            RuntimeObservation::Absent => {
                if let Some(id) = &incarnation {
                    // Proof of no writer precedes all replacement or sealing.
                    record.ready = false;
                    record.ready_reason = "RuntimeAbsent".into();
                    if record.runtime.is_some()
                        || (record.execution_started
                            && !matches!(record.state.as_str(), "suspended" | "reserved"))
                    {
                        record.state = if record.desired_execution == DesiredExecution::Paused {
                            "unsatisfied"
                        } else {
                            "recovery_required"
                        }
                        .into();
                    }
                    record
                        .fence
                        .get_or_insert_with(|| operation_id("recovery", &record.id));
                    self.progress(record)?;
                    self.gates.disconnect_for(&record.id, id);
                    self.current(record)?;
                    self.runtime(record.runtime_kind)?.delete(id).await?;
                    self.prove_absent(record.runtime_kind, id).await?;
                    self.release_network(id).await?;
                    record.runtime = None;
                    record.planned_runtime = None;
                    record.guest_hold_token = None;
                    self.progress(record)?;
                }
            }
            RuntimeObservation::Running => {
                record.state = "running".into();
            }
            RuntimeObservation::Paused => {
                record.state = "paused".into();
            }
        }
        self.current(record)?;
        // An interrupted launch may have created a writer before returning its
        // handle. Never overwrite that planned identity or start a second one.
        if record.runtime.is_none() && record.planned_runtime.is_some() {
            let id = record.planned_runtime.clone().unwrap();
            record.ready = false;
            record
                .fence
                .get_or_insert_with(|| operation_id("recovery", &record.id));
            self.progress(record)?;
            self.gates.disconnect_for(&record.id, &id);
            self.current(record)?;
            self.runtime(record.runtime_kind)?.delete(&id).await?;
            self.prove_absent(record.runtime_kind, &id).await?;
            self.release_network(&id).await?;
            record.planned_runtime = None;
            record.execution_started = true;
            self.adopt_working(record).await?;
            self.progress(record)?;
        }
        self.recover_sealed_plan(record).await?;
        match record.desired_execution {
            DesiredExecution::Reserved => {
                record.state = "reserved".into();
                record.ready = false;
                record.ready_reason = "Reserved".into();
            }
            DesiredExecution::Deleted => self.reconcile_delete(record).await?,
            DesiredExecution::Running => self.reconcile_running(record).await?,
            DesiredExecution::Paused => {
                let Some(runtime) = record.runtime.clone() else {
                    record.state = "unsatisfied".into();
                    record.ready_reason = "PausedMemoryLost".into();
                    refuse!(
                        FailedPrecondition,
                        "paused incarnation is absent; its memory cannot be restored"
                    );
                };
                if record.state != "paused" {
                    record.ready = false;
                    record
                        .fence
                        .get_or_insert_with(|| operation_id("pause", &record.id));
                    self.progress(record)?;
                    let token = record
                        .guest_hold_token
                        .clone()
                        .or_else(|| record.fence.clone())
                        .context("pause without fence")?;
                    self.current(record)?;
                    record.ready_reason = "GuestUnresponsive".into();
                    if let Some(reason) = self.drain_and_hold(&record.id, &token).await? {
                        record.ready_reason = "GuestBusy".into();
                        refuse!(Unavailable, "sandbox is busy: {reason}");
                    }
                    record.guest_hold_token = Some(token);
                    self.progress(record)?;
                    self.current(record)?;
                    self.gates.disconnect_for(&record.id, &runtime.id);
                    self.runtime(record.runtime_kind)?
                        .pause(&runtime.id)
                        .await?;
                    self.current(record)?;
                    require!(
                        matches!(
                            self.observe_runtime(record.runtime_kind, &runtime.id)
                                .await?,
                            RuntimeObservation::Paused
                        ),
                        Unavailable,
                        "runtime did not observe the requested paused incarnation"
                    );
                    self.current(record)?;
                    record.state = "paused".into();
                }
                record.ready = false;
                record.ready_reason = "Paused".into();
            }
            DesiredExecution::Suspended => {
                let selected_memory = record
                    .checkpoint
                    .as_deref()
                    .map(|id| self.generation(id))
                    .transpose()?
                    .is_some_and(|generation| generation.memory.is_some());
                let filesystem_conversion =
                    record.state == "suspended" && selected_memory && !record.suspend_memory;
                if record.suspend_memory {
                    if record.state == "paused" && record.guest_hold_token.is_none() {
                        record.ready_reason = "GuestHoldUnknown".into();
                        refuse!(
                            FailedPrecondition,
                            "memory suspension of a paused guest requires a known owned Hold token"
                        );
                    }
                    if record.runtime.is_none() && !(record.state == "suspended" && selected_memory)
                    {
                        record.state = "unsatisfied".into();
                        record.ready_reason = "IncompleteMemorySuspension".into();
                        refuse!(
                            FailedPrecondition,
                            "memory suspension lost its incarnation before a sealed memory checkpoint; files are retained"
                        );
                    }
                }
                if record.state != "suspended"
                    || record.runtime.is_some()
                    || record.prepared_generation != record.checkpoint
                    || filesystem_conversion
                {
                    if filesystem_conversion {
                        self.ensure_suspended_working(record).await?;
                    }
                    record.ready = false;
                    record
                        .fence
                        .get_or_insert_with(|| operation_id("suspend", &record.id));
                    self.progress(record)?;
                    let previous = if filesystem_conversion {
                        // A new immutable filesystem generation, never an
                        // in-place edit of a possibly named memory snapshot.
                        "recovery_required".to_owned()
                    } else if record.state == "suspended" {
                        "suspended".to_owned()
                    } else if record.runtime.is_none() {
                        "recovery_required".to_owned()
                    } else {
                        record.state.clone()
                    };
                    self.current(record)?;
                    self.suspend(record, &previous, record.suspend_memory)
                        .await?;
                    self.current(record)?;
                }
                record.ready = false;
                record.ready_reason = "Suspended".into();
            }
            DesiredExecution::Unspecified => unreachable!("migration runs before reconciliation"),
        }
        self.settle(record)
    }

    /// Compatibility recovery for catalogs written before atomic sealed
    /// publication. Never infer RAM from loose files: adopt only exact sealed
    /// metadata whose immutable capture still owns this command/write epoch.
    async fn recover_sealed_plan(&mut self, record: &mut SandboxRecord) -> Result<()> {
        if record.runtime.is_some() || record.planned_runtime.is_some() {
            return Ok(());
        }
        let Some(id) = record.planned_checkpoint.clone() else {
            return Ok(());
        };
        let working_id = record
            .working
            .as_ref()
            .map(|working| working.id.as_str())
            .or(record.planned_working.as_deref());
        if record.planned_checkpoint_revision != Some(record.revision)
            || record.planned_checkpoint_epoch != Some(record.write_epoch)
            || record.planned_checkpoint_working.as_deref() != working_id
            || working_id.is_none()
        {
            return Ok(());
        }
        let Some(generation) = self.catalog.record::<Generation>("generations", &id)? else {
            return Ok(());
        };
        record.ready_reason = "CheckpointRecoveryUnknown".into();
        require!(
            generation.source == record.id && generation.runtime == record.runtime_kind,
            FailedPrecondition,
            "sealed capture belongs to another source"
        );
        let payload = self
            .storage
            .discover_checkpoint(&id)
            .await?
            .context("sealed planned checkpoint payload is missing")?;
        require!(
            payload.id == generation.payload.id
                && payload.uuid == generation.payload.uuid
                && payload.filesystem_profile == generation.payload.filesystem_profile,
            FailedPrecondition,
            "sealed planned checkpoint payload identity changed"
        );
        self.current(record)?;
        self.publish_sealed_checkpoint(record, &generation).await
    }

    async fn ensure_suspended_working(&mut self, record: &mut SandboxRecord) -> Result<()> {
        self.adopt_working(record).await?;
        self.current(record)?;
        if let Some(working) = record.working.clone() {
            match self.storage.discover_working(&working.id).await? {
                Some(actual) => require!(
                    actual.uuid == working.uuid,
                    FailedPrecondition,
                    "prepared working-set identity changed"
                ),
                None => {
                    require!(
                        record.prepared_generation == record.checkpoint,
                        FailedPrecondition,
                        "current unsealed working set is missing"
                    );
                    record.working = None;
                    record.planned_working = None;
                }
            }
        }
        if record.working.is_none() {
            self.prepare_next(record).await;
            self.current(record)?;
            require!(
                record.working.is_some(),
                Unavailable,
                "sealed source could not be prepared"
            );
        }
        Ok(())
    }

    async fn reconcile_running(&mut self, record: &mut SandboxRecord) -> Result<()> {
        // An interrupted capture cannot survive reopening a writer: its data
        // belongs to the old write epoch even when it was already published by
        // storage before the capture call failed.
        self.retire_checkpoint_plan(record).await?;
        if record.runtime.is_none() {
            self.adopt_working(record).await?;
            self.current(record)?;
            // A retained current working set ALWAYS wins over any old checkpoint.
            let reuse = record.working.clone();
            let source = match &record.launch_source {
                LaunchSource::Checkpoint { generation } => {
                    Some(self.resolved_generation(&generation.clone()).await?)
                }
                LaunchSource::Image => None,
                LaunchSource::Current => {
                    require!(
                        reuse.is_some(),
                        FailedPrecondition,
                        "current working set is missing; refusing checkpoint rollback or empty replacement"
                    );
                    None
                }
                LaunchSource::Unspecified => unreachable!("launch source migration runs first"),
            };
            record.planned_working = Some(
                reuse
                    .as_ref()
                    .map(|w| w.id.clone())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            );
            record.planned_runtime = Some(uuid::Uuid::new_v4().to_string());
            record.ready = false;
            record.state = "creating".into();
            record.ready_reason = "Launching".into();
            record
                .fence
                .get_or_insert_with(|| operation_id("launch", &record.id));
            self.progress(record)?;
            self.current(record)?;
            self.launch(record, source, reuse).await?;
            // Persist returned identities even if a newer target arrived during
            // launch. The next pass owns stopping/pausing that incarnation.
            self.progress(record)?;
            record.state = "running".into();
        } else if record.state == "paused" {
            let runtime = record.runtime.clone().context("paused without runtime")?;
            self.writer_attempt(record)?;
            self.runtime(record.runtime_kind)?
                .resume(&runtime.id)
                .await?;
            record.state = "running".into();
            self.progress(record)?;
            self.gates.reconnectable_for(&record.id, &runtime.id);
            // Inspect GetGuest below before releasing: an admission fence is
            // not evidence that an arbitrary guest Hold token belongs to us.
        }
        let runtime = record
            .runtime
            .clone()
            .context("running target has no runtime")?;
        // A fresh bounded guest round-trip on the exact incarnation transport is
        // required, not merely a live VMM or cached host state.
        record.state = "running".into();
        if !record.ready {
            self.progress(record)?;
        }
        let client = self.gates.client_for(&record.id, &runtime.id)?;
        self.current(record)?;
        record.ready_reason = "GuestUnresponsive".into();
        let mut guest = client
            .get_guest_with_options(
                pb::GetGuestRequest::default(),
                CallOptions::default().with_timeout(GUEST_CALL),
            )
            .await
            .map_err(|error| {
                fault(
                    Code::Unavailable,
                    format!("guest readiness failed: {error}"),
                )
            })?
            .into_owned();
        self.current(record)?;
        if !guest.hold_token.is_empty() {
            let owned = record
                .guest_hold_token
                .as_deref()
                .or(record.fence.as_deref());
            if owned == Some(guest.hold_token.as_str()) {
                self.writer_attempt(record)?;
                self.release(&record.id, &guest.hold_token).await?;
                record.guest_hold_token = None;
                self.progress(record)?;
                self.current(record)?;
                guest = client
                    .get_guest_with_options(
                        pb::GetGuestRequest::default(),
                        CallOptions::default().with_timeout(GUEST_CALL),
                    )
                    .await
                    .map_err(|error| {
                        fault(
                            Code::Unavailable,
                            format!("guest readiness after release failed: {error}"),
                        )
                    })?
                    .into_owned();
            }
            if !guest.hold_token.is_empty() {
                record.ready_reason = "GuestHeld".into();
                refuse!(Unavailable, "guest is held by an unowned lifecycle token");
            }
        }
        record.ready_reason = "ObservationUnknown".into();
        match self
            .observe_runtime(record.runtime_kind, &runtime.id)
            .await?
        {
            RuntimeObservation::Running => {}
            _ => refuse!(
                Unavailable,
                "incarnation changed or stopped during guest readiness"
            ),
        }
        self.current(record)?;
        record.ready = true;
        record.ready_reason = "GuestReady".into();
        record.fence = None;
        Ok(())
    }

    async fn observe_runtime(&mut self, kind: RuntimeKind, id: &str) -> Result<RuntimeObservation> {
        #[cfg(test)]
        let timeout = self.observation_timeout;
        #[cfg(not(test))]
        let timeout = Some(Duration::from_secs(5));
        let runtime = self.runtime(kind)?;
        match timeout {
            Some(timeout) => tokio::time::timeout(timeout, runtime.observe(id))
                .await
                .context("runtime observation timed out")?,
            None => runtime.observe(id).await,
        }
    }

    pub(super) async fn prove_absent(&mut self, kind: RuntimeKind, id: &str) -> Result<()> {
        require!(
            matches!(
                self.observe_runtime(kind, id).await?,
                RuntimeObservation::Absent
            ),
            Unavailable,
            "previous incarnation writer has not been proven gone"
        );
        Ok(())
    }

    async fn reconcile_delete(&mut self, record: &mut SandboxRecord) -> Result<()> {
        record.state = "deleting".into();
        record.launch_source = LaunchSource::Current;
        record.ready = false;
        record.ready_reason = "Deleting".into();
        record
            .fence
            .get_or_insert_with(|| operation_id("delete", &record.id));
        self.progress(record)?;
        if let Some(runtime) = record.runtime.clone() {
            self.gates.disconnect_for(&record.id, &runtime.id);
            self.current(record)?;
            self.runtime(record.runtime_kind)?
                .delete(&runtime.id)
                .await?;
            self.prove_absent(record.runtime_kind, &runtime.id).await?;
            self.release_network(&runtime.id).await?;
            record.runtime = None;
            record.planned_runtime = None;
            self.progress(record)?;
        }
        self.adopt_working(record).await?;
        self.current(record)?;
        if let Some(working) = &record.working {
            self.storage.delete_working(working).await?;
        }
        record.working = None;
        record.planned_working = None;
        record.prepared_generation = None;
        if let Some(planned) = record.planned_checkpoint.clone()
            && record.checkpoint.as_deref() != Some(&planned)
        {
            self.current(record)?;
            if self
                .catalog
                .record::<Generation>("generations", &planned)?
                .is_some()
            {
                self.gc_generation(&planned).await?;
            } else if let Some(payload) = self.storage.discover_checkpoint(&planned).await? {
                self.delete_checkpoint_owned(&payload).await?;
            }
        }
        let checkpoint = record.checkpoint.take();
        if checkpoint.is_some() {
            record.planned_checkpoint = checkpoint.clone();
        }
        // Release the selected generation pin, but retain the cleanup identity
        // and the live name reservation until every finalizer has succeeded.
        // A retry must never reintroduce a name after a premature tombstone.
        self.progress(record)?;
        if let Some(checkpoint) = checkpoint {
            self.gc_generation(&checkpoint).await?;
        }
        for generation in self
            .catalog
            .records::<Generation>("pending_generation_gc")?
        {
            if generation.source == record.id {
                self.gc_generation(&generation.id).await?;
            }
        }
        record.planned_checkpoint = None;
        record.planned_checkpoint_revision = None;
        record.planned_checkpoint_epoch = None;
        record.planned_checkpoint_working = None;
        record.launch_source = LaunchSource::Current;
        record.guest_hold_token = None;
        record.state = "deleted".into();
        record.fence = None;
        record.ready_reason = "Deleted".into();
        Ok(())
    }

    fn settle(&self, record: &mut SandboxRecord) -> Result<()> {
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        self.current(record)?;
        record.observed_generation = record.generation;
        record.observed_at = now();
        record.error = None;
        record.controller_error = None;
        let op = record.pending_operation.take();
        if op.is_none()
            && let Some(previous) = self
                .catalog
                .record::<SandboxRecord>("sandboxes", &record.id)?
            && Self::same_status(&previous, record)?
        {
            *record = previous;
            self.gates.sync(record);
            return Ok(());
        }
        let merged = self.merge_status(record)?;
        *record = merged;
        let sandbox = self.sandbox_pb(record);
        if let Some(op) = op {
            self.catalog.finish_operation_with_record(
                &op,
                json!({"sandbox":serde_json::to_value(&sandbox)?}),
                "sandboxes",
                &record.id,
                record,
                &owner(&record.id),
                &sandbox_pins(record),
            )?;
        } else {
            self.catalog.put_record_and_pins(
                "sandboxes",
                &record.id,
                record,
                &owner(&record.id),
                &sandbox_pins(record),
            )?;
        }
        self.gates.sync(record);
        Ok(())
    }

    /// Replacement startup model: retain latest writable files, not live RAM.
    /// No desired target is changed and interrupted deletion remains deletion.
    pub async fn recover(&mut self) -> Result<()> {
        for mut record in self.catalog.records::<SandboxRecord>("sandboxes")? {
            self.migrate_record(&mut record)?;
            if !record.live() {
                self.gates.sync(&record);
                continue;
            }
            record.ready = false;
            record.ready_reason = "StartupRecovery".into();
            record
                .fence
                .get_or_insert_with(|| operation_id("recovery", &record.id));
            self.save(&record)?;
            let source_phase = record.state.clone();
            let never_launched = !record.execution_started;
            let sealed_source = record.runtime.is_none() && source_phase == "suspended";
            let incarnation = record
                .runtime
                .as_ref()
                .map(|r| r.id.clone())
                .or_else(|| record.planned_runtime.clone());
            if let Some(id) = incarnation {
                self.gates.disconnect_for(&record.id, &id);
                let teardown = async {
                    self.runtime(record.runtime_kind)?.delete(&id).await?;
                    self.prove_absent(record.runtime_kind, &id).await
                }
                .await;
                if let Err(error) = teardown {
                    record.state = "recovery_required".into();
                    record.ready_reason = "StartupTeardownUnknown".into();
                    record.controller_error = Some(format!("startup teardown: {error:#}"));
                    self.save(&record)?;
                    continue;
                }
                if let Err(error) = self.release_network(&id).await {
                    record.state = "recovery_required".into();
                    record.ready_reason = "StartupTeardownUnknown".into();
                    record.controller_error = Some(format!("startup network release: {error:#}"));
                    self.save(&record)?;
                    continue;
                }
                record.runtime = None;
                record.planned_runtime = None;
                record.guest_hold_token = None;
                if let Err(error) = self.adopt_working(&mut record).await {
                    record.state = "recovery_required".into();
                    record.ready_reason = "StartupWorkingSetUnknown".into();
                    record.controller_error =
                        Some(format!("startup working-set recovery: {error:#}"));
                    self.save(&record)?;
                    continue;
                }
                record.state =
                    if never_launched && matches!(source_phase.as_str(), "reserved" | "creating") {
                        source_phase.clone()
                    } else if sealed_source {
                        "suspended".into()
                    } else if record.desired_execution == DesiredExecution::Paused {
                        "unsatisfied".into()
                    } else {
                        "recovery_required".into()
                    };
                record.ready_reason = if record.desired_execution == DesiredExecution::Paused {
                    "PausedMemoryLost"
                } else {
                    "StartupReplacement"
                }
                .into();
            }
            self.save(&record)?;
        }
        Ok(())
    }
}
