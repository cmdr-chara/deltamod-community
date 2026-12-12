use super::*;

pub(super) fn encode_state_frame(state: &PersistedState) -> Result<Vec<u8>, StoreError> {
    encode_state_frame_with_magic(state, FRAME_MAGIC)
}

pub(super) fn encode_compacted_state_frame(state: &PersistedState) -> Result<Vec<u8>, StoreError> {
    encode_state_frame_with_magic(state, COMPACTED_FRAME_MAGIC)
}

pub(super) fn encode_state_frame_with_magic(
    state: &PersistedState,
    magic: &[u8; 8],
) -> Result<Vec<u8>, StoreError> {
    let payload = serde_json::to_vec(state)?;
    if payload.is_empty() || payload.len() > MAX_STATE_BYTES {
        return Err(StoreError::Corrupt("state size"));
    }
    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + payload.len());
    frame.extend_from_slice(magic);
    frame.extend_from_slice(&state.store_sequence.to_be_bytes());
    frame.extend_from_slice(
        &u64::try_from(payload.len())
            .map_err(|_| StoreError::Corrupt("state size"))?
            .to_be_bytes(),
    );
    frame.extend_from_slice(&Sha256::digest(&payload));
    frame.extend_from_slice(&payload);
    Ok(frame)
}

pub(super) fn replay_frames(
    bytes: &[u8],
    initial_expected_sequence: u64,
) -> Result<(PersistedState, usize), StoreError> {
    let mut offset = 0_usize;
    let mut latest = PersistedState::default();
    let mut expected_sequence = initial_expected_sequence;
    let mut observed_generation_completions = BTreeMap::new();
    while offset < bytes.len() {
        if bytes.len() - offset < FRAME_HEADER_BYTES {
            break;
        }
        let magic = &bytes[offset..offset + 8];
        let compacted_base = offset == 0 && magic == COMPACTED_FRAME_MAGIC;
        if magic != FRAME_MAGIC && !compacted_base {
            return Err(StoreError::Corrupt("frame magic"));
        }
        let sequence = u64::from_be_bytes(
            bytes[offset + 8..offset + 16]
                .try_into()
                .map_err(|_| StoreError::Corrupt("frame sequence"))?,
        );
        let length = u64::from_be_bytes(
            bytes[offset + 16..offset + 24]
                .try_into()
                .map_err(|_| StoreError::Corrupt("frame length"))?,
        );
        let length = usize::try_from(length).map_err(|_| StoreError::Corrupt("frame length"))?;
        if length == 0 || length > MAX_STATE_BYTES {
            return Err(StoreError::Corrupt("frame size"));
        }
        let frame_end = offset
            .checked_add(FRAME_HEADER_BYTES)
            .and_then(|value| value.checked_add(length))
            .ok_or(StoreError::Corrupt("frame overflow"))?;
        if frame_end > bytes.len() {
            break;
        }
        if compacted_base {
            if sequence == 0 {
                return Err(StoreError::Corrupt("frame sequence"));
            }
            expected_sequence = sequence;
        }
        if sequence != expected_sequence {
            return Err(StoreError::Corrupt("frame ordering"));
        }
        let payload = &bytes[offset + FRAME_HEADER_BYTES..frame_end];
        let expected_hash = &bytes[offset + 24..offset + 56];
        if Sha256::digest(payload).as_slice() != expected_hash {
            return Err(StoreError::Corrupt("frame hash"));
        }
        let mut state: PersistedState = serde_json::from_slice(payload)?;
        if state.store_sequence != sequence {
            return Err(StoreError::Corrupt("store sequence"));
        }
        for generation in state
            .generations
            .values_mut()
            .filter(|generation| generation.completed_at_ms.is_some())
        {
            let completion_sequence = if compacted_base {
                generation
                    .completion_sequence
                    .ok_or(StoreError::Corrupt("recovery completion sequence"))?
            } else {
                *observed_generation_completions
                    .entry(generation.generation_id.clone())
                    .or_insert(sequence)
            };
            if generation
                .completion_sequence
                .is_some_and(|stored| stored != completion_sequence)
            {
                return Err(StoreError::Corrupt("recovery completion sequence"));
            }
            generation.completion_sequence = Some(completion_sequence);
            observed_generation_completions
                .entry(generation.generation_id.clone())
                .or_insert(completion_sequence);
            let completed_at_ms = generation
                .completed_at_ms
                .ok_or(StoreError::Corrupt("recovery completion time"))?;
            if generation.size_bytes.is_none() {
                generation.size_bytes = Some(0);
            }
            if generation.last_accessed_at_ms.is_none() {
                generation.last_accessed_at_ms = Some(completed_at_ms);
            }
        }
        state.validate()?;
        offset = frame_end;
        latest = state;
        if sequence == u64::MAX {
            if offset != bytes.len() {
                return Err(StoreError::Corrupt("frames after exhausted sequence"));
            }
            break;
        }
        expected_sequence = sequence + 1;
    }
    Ok((latest, offset))
}
