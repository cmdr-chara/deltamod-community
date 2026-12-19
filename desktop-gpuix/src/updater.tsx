// SPDX-FileCopyrightText: 2026 Deltamod Community contributors
// SPDX-License-Identifier: EUPL-1.2
import { useSyncExternalStore } from 'react';
import type { UpdateRuntime } from './updater.mjs';
import { useMessages } from './i18n.js';
import { Action, GlassPanel, Label, column, row } from './ui.js';

export function UpdatePanel({ runtime }: { runtime: UpdateRuntime }) {
  const state = useSyncExternalStore(runtime.subscribe, runtime.getSnapshot);
  const t = useMessages();
  const busy = state.status === 'checking' || state.status === 'installing';
  return <GlassPanel testId="gpuix-updater">
    <div style={{ ...column, gap: 5 }}><Label size={18} bold>{t('GPUIX updates')}</Label>
      <Label muted>{t('Signed packages use a separate GPUIX feed and cannot consume the Tauri updater channel.')}</Label></div>
    <div style={row}><Action disabled={busy} onClick={() => void runtime.check()}>{state.status === 'checking' ? t('Checking...') : t('Check for updates')}</Action>
      {state.status === 'available' && state.update && <Action primary disabled={busy} ariaLabel={t('Install update {version}', { version: state.update.version })} onClick={() => void runtime.install()}>{t('Install {version}', { version: state.update.version })}</Action>}</div>
    {state.status === 'current' && <Label muted>{t('You are running the latest GPUIX package.')}</Label>}
    {state.status === 'installed' && <Label>{t('Update verified and installed. Quit and reopen Deltamod to use it.')}</Label>}
    {state.status === 'error' && <Label>{state.error}</Label>}
  </GlassPanel>;
}
