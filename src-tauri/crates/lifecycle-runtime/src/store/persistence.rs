use super::*;

impl DurableLifecycleStore {
    pub(super) fn verify_root_identity(&self) -> Result<(), StoreError> {
        let current = inspect_path(&self.root, StoreObjectKind::Directory)
            .map_err(|error| map_bound_identity_error(error, "store root"))?;
        if current != self.identity.root {
            return Err(StoreError::StoreIdentityChanged("store root"));
        }
        Ok(())
    }

    pub(super) fn verify_and_bind_lock(
        &self,
        lock: &File,
    ) -> Result<StableObjectIdentity, StoreError> {
        let current = verify_opened_path(&self.lock_path, lock, StoreObjectKind::RegularFile)
            .map_err(|error| map_bound_identity_error(error, "store lock"))?;
        bind_identity(&self.identity.lock, &current, "store lock")?;
        Ok(current)
    }

    pub(super) fn verify_and_bind_log(
        &self,
        log: &File,
    ) -> Result<StableObjectIdentity, StoreError> {
        let current = verify_opened_path(&self.log_path, log, StoreObjectKind::RegularFile)
            .map_err(|error| map_bound_identity_error(error, "store log"))?;
        bind_identity(&self.identity.log, &current, "store log")?;
        Ok(current)
    }

    pub(super) fn replace_bound_log_identity(
        &self,
        expected: &StableObjectIdentity,
        replacement: StableObjectIdentity,
    ) -> Result<(), StoreError> {
        let mut binding = self
            .identity
            .log
            .lock()
            .map_err(|_| StoreError::StoreIdentityChanged("store log binding"))?;
        if binding.as_ref() != Some(expected) {
            return Err(StoreError::StoreIdentityChanged("store log binding"));
        }
        *binding = Some(replacement);
        Ok(())
    }

    pub(super) fn bound_log_identity(&self) -> Result<Option<StableObjectIdentity>, StoreError> {
        self.identity
            .log
            .lock()
            .map(|identity| identity.clone())
            .map_err(|_| StoreError::StoreIdentityChanged("store log binding"))
    }

    pub(super) fn current_store_identity(
        &self,
        log: StableObjectIdentity,
    ) -> Result<PersistedStoreIdentity, StoreError> {
        let lock = self
            .identity
            .lock
            .lock()
            .map_err(|_| StoreError::StoreIdentityChanged("store lock binding"))?
            .clone()
            .ok_or(StoreError::StoreIdentityChanged("store lock binding"))?;
        Ok(PersistedStoreIdentity {
            root: self.identity.root.clone(),
            lock,
            log,
        })
    }

    pub(super) fn verify_persisted_identity(
        &self,
        state: &PersistedState,
    ) -> Result<(), StoreError> {
        let Some(expected) = &state.store_identity else {
            return Ok(());
        };
        let lock = self
            .identity
            .lock
            .lock()
            .map_err(|_| StoreError::StoreIdentityChanged("store lock binding"))?
            .clone();
        let log = self.bound_log_identity()?;
        if !same_persisted_object(&expected.root, Some(&self.identity.root))
            || !same_persisted_object(&expected.lock, lock.as_ref())
            || !same_persisted_object(&expected.log, log.as_ref())
        {
            return Err(StoreError::StoreIdentityChanged("persisted store identity"));
        }
        Ok(())
    }

    pub(super) fn lock_and_load(&self) -> Result<(File, PersistedState), StoreError> {
        self.verify_root_identity()?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        configure_no_follow(&mut options);
        let lock = options.open(&self.lock_path).map_err(|error| {
            map_store_object_open_error(
                error,
                &self.lock_path,
                StoreObjectKind::RegularFile,
                "store lock",
            )
        })?;
        self.verify_and_bind_lock(&lock)?;
        lock.lock()?;
        self.verify_root_identity()?;
        self.verify_and_bind_lock(&lock)?;
        let (state, valid_length, log) = self.load_locked()?;
        self.clock.raise_floor(state.trusted_time_floor_ms);
        self.verify_persisted_identity(&state)?;
        if let Some(log) = log {
            let metadata = log.metadata()?;
            if metadata.len() > valid_length {
                self.verify_root_identity()?;
                self.verify_and_bind_lock(&lock)?;
                self.verify_and_bind_log(&log)?;
                log.set_len(valid_length)?;
                log.sync_all()?;
                self.verify_and_bind_log(&log)?;
            }
        }
        Ok((lock, state))
    }

    pub(super) fn load_locked(&self) -> Result<(PersistedState, u64, Option<File>), StoreError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        configure_no_follow(&mut options);
        let mut file = match options.open(&self.log_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if self.bound_log_identity()?.is_some() {
                    return Err(StoreError::StoreIdentityChanged("store log missing"));
                }
                return Ok((PersistedState::default(), 0, None));
            }
            Err(error) => {
                return Err(map_store_object_open_error(
                    error,
                    &self.log_path,
                    StoreObjectKind::RegularFile,
                    "store log",
                ));
            }
        };
        self.verify_and_bind_log(&file)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        self.verify_and_bind_log(&file)?;
        let (latest, offset) = replay_frames(&bytes, 1)?;
        Ok((
            latest,
            u64::try_from(offset).map_err(|_| StoreError::Corrupt("log length"))?,
            Some(file),
        ))
    }

    pub(super) fn append_frame_locked(
        &mut self,
        lock: &File,
        state: &mut PersistedState,
    ) -> Result<(), StoreError> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        configure_no_follow(&mut options);
        let mut file = options.open(&self.log_path).map_err(|error| {
            map_store_object_open_error(
                error,
                &self.log_path,
                StoreObjectKind::RegularFile,
                "store log",
            )
        })?;
        let log_identity = self.verify_and_bind_log(&file)?;
        state.store_identity = Some(self.current_store_identity(log_identity)?);
        state.store_sequence = next_store_sequence(state.store_sequence)?;
        state.validate()?;
        let frame = encode_state_frame(state)?;
        self.verify_root_identity()?;
        self.verify_and_bind_lock(lock)?;
        self.verify_and_bind_log(&file)?;
        file.write_all(&frame)?;
        file.flush()?;
        file.sync_all()?;
        #[cfg(not(windows))]
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    pub(super) fn persist_trusted_time_locked(
        &mut self,
        lock: &File,
        state: &mut PersistedState,
    ) -> Result<u64, StoreError> {
        let now_ms = self.now_ms();
        let previous_floor = state.trusted_time_floor_ms;
        state.trusted_time_floor_ms = state.trusted_time_floor_ms.max(now_ms);
        if previous_floor < now_ms
            && state
                .active_leases
                .values()
                .any(|lease| !lease.active_at(now_ms))
        {
            self.append_frame_locked(lock, state)?;
        }
        Ok(state.trusted_time_floor_ms)
    }

    pub(super) fn persist_trusted_time_from_durable_locked(
        &mut self,
        lock: &File,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let (mut durable, _, _) = self.load_locked()?;
        self.verify_persisted_identity(&durable)?;
        if durable.trusted_time_floor_ms < now_ms {
            durable.trusted_time_floor_ms = now_ms;
            self.append_frame_locked(lock, &mut durable)?;
        }
        Ok(())
    }

    pub(super) fn lock_and_load_authoritative(
        &mut self,
    ) -> Result<(File, PersistedState, u64), StoreError> {
        let (lock, mut state) = self.lock_and_load()?;
        let now_ms = self.persist_trusted_time_locked(&lock, &mut state)?;
        Ok((lock, state, now_ms))
    }

    pub(super) fn append_locked_with_validation<F>(
        &mut self,
        lock: &File,
        state: &mut PersistedState,
        checkpoint: Option<JournalCheckpointKind>,
        authority: Option<&OperationLease>,
        validate: F,
    ) -> Result<(), StoreError>
    where
        F: FnOnce() -> Result<(), StoreError>,
    {
        if let Some(kind) = &checkpoint {
            self.check_fault(FaultPoint::BeforeJournalCas(kind.clone()))?;
        }
        let now_ms = self.now_ms();
        if authority.is_some_and(|lease| !lease.active_at(now_ms)) {
            self.persist_trusted_time_from_durable_locked(lock, now_ms)?;
            return Err(StoreError::LostLease);
        }
        state.trusted_time_floor_ms = state.trusted_time_floor_ms.max(now_ms);
        validate()?;
        self.verify_root_identity()?;
        self.verify_and_bind_lock(lock)?;
        let final_now_ms = self.now_ms();
        if authority.is_some_and(|lease| !lease.active_at(final_now_ms)) {
            self.persist_trusted_time_from_durable_locked(lock, final_now_ms)?;
            return Err(StoreError::LostLease);
        }
        state.trusted_time_floor_ms = state.trusted_time_floor_ms.max(final_now_ms);
        self.append_frame_locked(lock, state)?;
        if let Some(kind) = checkpoint {
            self.check_fault(FaultPoint::AfterJournalCas(kind))?;
        }
        Ok(())
    }

    pub(super) fn append_locked(
        &mut self,
        lock: &File,
        state: &mut PersistedState,
        checkpoint: Option<JournalCheckpointKind>,
        authority: Option<&OperationLease>,
    ) -> Result<(), StoreError> {
        self.append_locked_with_validation(lock, state, checkpoint, authority, || Ok(()))
    }
}
