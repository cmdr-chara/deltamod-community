// SPDX-FileCopyrightText: 2026 Deltamod Community contributors
// SPDX-License-Identifier: EUPL-1.2
import { useState, useSyncExternalStore, useEffect, useMemo, useRef, useContext, type RefObject } from 'react';
import { useGpuixRequired, type PublicInstance, type EventPayload } from '@gpuix/react';
import type { AppModel } from './model.mjs';
import { queryMods, DEFAULT_LIBRARY } from './model.mjs';
import type { DesktopFeatures } from './features.mjs';
import type { ManagedRuntime } from './managed.mjs';
import { ManagedLibraryPanel, ProtocolImportDialog } from './managed-ui.js';
import type { UpdateRuntime } from './updater.mjs';
import { LanguageContext, useMessages } from './i18n.js';
import { languages } from './languages.mjs';
import { ModDetailDialog, LinkDialog } from './presentation.js';
import { ThemeResources } from './media-ui.js';
import { ThemePaletteView, OptionsView, CreditsView } from './tauri-parity.js';
import type { Mod, Installation, Preferences, Route, Snapshot, LibraryQuery } from './contracts.js';
import { Palette, colors, row, column, Label, Action, GlassPanel, Page, Empty, Chip, InfoDialog } from './ui.js';

type Modal = { kind: 'mod'; item: Mod } | { kind: 'installation'; item: Installation } | { kind: 'about' | 'help' | 'games' | 'detach' | 'link' } | null;
const routes: { id: Route; label: string; icon: string }[] = [
  { id: 'home', label: 'Home', icon: 'home' }, { id: 'library', label: 'Mod library', icon: 'library' },
  { id: 'settings', label: 'Options', icon: 'settings' }, { id: 'installations', label: 'Installation manager', icon: 'folder' },
  { id: 'shop', label: 'Mod Shop', icon: 'shop' }, { id: 'credits', label: 'Information and credits', icon: 'credits' },
];
const paths: Record<string, string> = {
  home: 'M3 11 12 3l9 8v10h-6v-7H9v7H3z', library: 'M4 3h4v18H4zM11 3h4v18h-4zM18 4l3 16',
  folder: 'M3 6h7l2 3h9v11H3z', shop: 'M3 9l3-5h12l3 5M4 9v12h16V9M9 21v-7h6v7',
  heart: 'M12 21 3 12C-3 3 8-1 12 6c4-7 15-3 9 6z', credits: 'M4 4h16v16H4zM8 8h8M8 12h8M8 16h5',
  settings: 'M12 3v4m0 10v4M3 12h4m10 0h4M5 5l3 3m8 8 3 3M5 19l3-3m8-8 3-3M16 12a4 4 0 1 1-8 0 4 4 0 0 1 8 0',
  minimize: 'M3 12h18', maximize: 'M4 4h16v16H4z', close: 'M5 5l14 14M19 5 5 19',
};
function Icon({ name, color = colors.muted, size = 20 }: { name: string; color?: string; size?: number }) {
  return <svg source={`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="${paths[name] || paths.home}" fill="none" stroke="${color}" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>`}
    style={{ width: size, height: size, color }} />;
}
function ModArtwork({ name, size = 76 }: { name: string; size?: number }) {
  const resourcesRoot = useContext(ThemeResources);
  const theme = useContext(Palette);
  return resourcesRoot
    ? <img src={`${resourcesRoot}/web/img/mod-placeholder.png`} alt={`${name} cover`} style={{ width: size, height: size, borderRadius: 10, objectFit: 'cover' }} />
    : <div aria-hidden="true" style={{ width: size, height: size, flexShrink: 0, borderRadius: 10, backgroundColor: `${theme.accent}33`, alignItems: 'center', justifyContent: 'center' }}><Icon name="heart" color={theme.accent} size={Math.round(size * 0.4)} /></div>;
}

const titleForRoute = (route: Route, t: (key: string) => string) => {
  const titles: Record<Route, string> = {
    home: t('Mods'), library: t('Installed mods'), settings: t('Options'), installations: t('Installation manager'),
    shop: t('Mod Shop'), credits: t('Credits'), themes: t('Themes'),
  };
  return titles[route];
};

function RailButton({ route, active, label, icon, onClick }: { route: Route; active: boolean; label: string; icon: string; onClick: () => void }) {
  const theme = useContext(Palette);
  return <div testId={`nav-${route}`} role="button" aria-label={label} aria-current={active ? 'page' : undefined} tabIndex={0}
    onClick={onClick} onKeyDown={(event: EventPayload) => { if (event.key === 'enter' || event.key === 'space') onClick(); }}
    style={{ position: 'relative', display: 'flex', width: 46, height: 46, alignItems: 'center', justifyContent: 'center',
      borderRadius: 14, backgroundColor: active ? '#ffffff1f' : '#ffffff00', hover: { backgroundColor: '#ffffff14' } }}>
    {active && <div style={{ position: 'absolute', left: 0, top: 8, bottom: 8, width: 3, borderRadius: 2, backgroundColor: theme.accent }} />}
    <Icon name={icon} color={active ? theme.accent : colors.muted} size={26} />
  </div>;
}

function WindowControl({ label, icon, onClick, danger = false }: { label: string; icon: string; onClick: () => void; danger?: boolean }) {
  return <div role="button" aria-label={label} tabIndex={0} onClick={onClick}
    onKeyDown={(event: EventPayload) => { if (event.key === 'enter' || event.key === 'space') onClick(); }}
    style={{ display: 'flex', width: 38, height: 30, alignItems: 'center', justifyContent: 'center', borderRadius: 7,
      backgroundColor: '#ffffff00', hover: { backgroundColor: danger ? '#d62f3d' : '#ffffff14' } }}>
    <Icon name={icon} color={colors.text} size={16} />
  </div>;
}

interface AppProps { model: AppModel; features: DesktopFeatures; managed: ManagedRuntime; updater: UpdateRuntime; overrides: { reducedMotion: boolean | null; opaque: boolean | null }; onCommitted: () => void }
export function App(props: AppProps) {
  const presentation = useSyncExternalStore(props.features.subscribe, props.features.getSnapshot);
  return <LanguageContext.Provider value={presentation.preferences.locale}><AppContent {...props} /></LanguageContext.Provider>;
}
function AppContent({ model, features, managed, updater, overrides, onCommitted }: AppProps) {
  const t = useMessages();
  const state = useSyncExternalStore(model.subscribe, model.getSnapshot);
  const presentation = useSyncExternalStore(features.subscribe, features.getSnapshot);
  const managedState = useSyncExternalStore(managed.subscribe, managed.getSnapshot);
  const renderer = useGpuixRequired();
  const resourcesRoot = useContext(ThemeResources);
  const [modal, setModal] = useState<Modal>(null);
  const searchRef = useRef<PublicInstance | null>(null);
  const pickerOpen = useRef(false);
  const [searchFocus, setSearchFocus] = useState(0);
  const snapshot = state.snapshot;
  const busy = state.loading || state.saving || state.shop.status === 'loading' || presentation.saving || presentation.detail.status === 'loading' || managedState.loading || !!managedState.busy;
  const prefs = snapshot?.preferences || { themeId: 'base', accent: '#cd4451', reducedMotion: true, opaque: true };
  const theme: Preferences = { ...prefs, reducedMotion: overrides.reducedMotion ?? prefs.reducedMotion, opaque: overrides.opaque ?? prefs.opaque };
  useEffect(() => { if (snapshot) onCommitted(); }, [snapshot, onCommitted]);
  useEffect(() => {
    if (state.route === 'shop' && state.shop.status === 'idle' && state.shop.gameId && !state.loading) void model.browse('');
  }, [state.route, state.shop.status, state.shop.gameId, state.loading, model]);
  // The Tauri shell always paints the selected theme's still background. The
  // preview preference still controls the optional media card; this request is
  // only the safe, contained artwork used by the shell itself.
  useEffect(() => {
    if (snapshot?.preferences.themeId) void features.loadTheme(snapshot.preferences.themeId, true);
  }, [features, snapshot?.preferences.themeId]);
  useEffect(() => { setModal(null); }, [state.profileEpoch]);
  useEffect(() => {
    if (searchFocus && searchRef.current) renderer.focusElement?.(searchRef.current.id);
  }, [searchFocus, state.route, renderer]);
  useEffect(() => model.onShortcut(shortcut => {
    // DialogPopup owns modal Tab traversal. Never also advance window focus.
    if (modal || presentation.detail.status !== 'idle' || presentation.pendingLink || managedState.protocol.status !== 'idle') {
      if (shortcut.action === 'close') {
        setModal(null); features.closeDetail(); features.dismissLink();
        if (managedState.protocol.status === 'importing') void managed.cancelProtocol();
        else managed.dismissProtocol();
      }
      return;
    }
    const current = model.state;
    const working = current.loading || current.saving || current.shop.status === 'loading' || features.state.saving;
    switch (shortcut.action) {
      case 'tab-next': renderer.focusNext?.(); break;
      case 'tab-previous': renderer.focusPrevious?.(); break;
      case 'navigate': model.navigate(shortcut.route); break;
      case 'back': model.goBack(); break;
      case 'forward': model.goForward(); break;
      case 'refresh': if (!working) void model.refresh().catch(() => {}); break;
      case 'attach': if (!working) void attach(); break;
      case 'help': setModal({ kind: 'help' }); break;
      case 'search':
        if (current.route !== 'library' && current.route !== 'shop') model.navigate('library');
        setSearchFocus(value => value + 1);
        break;
    }
  }), [model, renderer, modal, features, managed, managedState.protocol.status, presentation.detail.status, presentation.pendingLink, t]);

  async function attach() {
    if (pickerOpen.current || model.state.loading || model.state.saving || model.state.shop.status === 'loading' || features.state.saving || features.state.detail.status === 'loading') return;
    pickerOpen.current = true;
    try {
      if (!renderer.promptForPaths) throw new Error('Native folder picker is unavailable on this runtime.');
      const files = await renderer.promptForPaths({ files: false, directories: true, multiple: false, prompt: t('Read a Deltamod profile') });
      if (files?.[0]) await model.attachProfile(files[0]);
    } catch (error) { model.update({ error: error instanceof Error ? error.message : String(error) }); }
    finally { pickerOpen.current = false; }
  }
  return <Palette.Provider value={theme}>
    <div style={{ ...row, width: '100%', height: '100%', alignItems: 'stretch', gap: 0, position: 'relative', backgroundColor: '#08080a' }}>
      {presentation.theme.value?.imagePath && <img src={presentation.theme.value.imagePath} alt="" aria-hidden="true"
        style={{ position: 'absolute', top: 0, right: 0, bottom: 0, left: 0, width: '100%', height: '100%', objectFit: 'cover', opacity: 0.34, pointerEvents: 'none' }} />}
      <div style={{ ...column, width: 70, height: '100%', flexShrink: 0, paddingTop: 40, paddingBottom: 12, alignItems: 'center',
        backgroundColor: '#0c0b0daa', borderRightWidth: 1, borderColor: '#ffffff12' }}>
        <div role="navigation" aria-label={t('Main navigation')} style={{ ...column, flexGrow: 1, alignItems: 'center', gap: 8, paddingTop: 42 }}>
          {routes.map(route => <RailButton key={route.id} route={route.id} active={state.route === route.id} label={t(route.label)} icon={route.icon} onClick={() => model.navigate(route.id)} />)}
        </div>
        <div testId="language-toggle" role="button" aria-label={t('Language')} aria-description={t('Change interface language')} tabIndex={busy ? -1 : 0}
          onClick={() => {
            if (busy) return;
            const index = languages.findIndex(item => item.id === presentation.preferences.locale);
            void features.savePreferences({ locale: languages[(index + 1) % languages.length]!.id });
          }}
          onKeyDown={(event: EventPayload) => { if (!busy && (event.key === 'enter' || event.key === 'space')) { const index = languages.findIndex(item => item.id === presentation.preferences.locale); void features.savePreferences({ locale: languages[(index + 1) % languages.length]!.id }); } }}
          style={{ width: 44, height: 44, alignItems: 'center', justifyContent: 'center', borderRadius: 14, opacity: busy ? 0.5 : 1, hover: { backgroundColor: '#ffffff14' } }}>
          <Label size={12} bold ink={theme.accent}>{presentation.preferences.locale.toUpperCase()}</Label>
        </div>
      </div>
      {resourcesRoot && <div aria-hidden="true" style={{ position: 'absolute', top: -22, left: -20, width: 95, height: 95, opacity: 0.42, pointerEvents: 'none' }}>
        <img src={`${resourcesRoot}/web/img/packIcon.png`} alt="" style={{ width: '100%', height: '100%', objectFit: 'contain' }} />
      </div>}
      <div style={{ ...column, flexGrow: 1, minWidth: 0, minHeight: 0, gap: 0 }}>
        <div style={{ ...row, height: 40, paddingLeft: 20, justifyContent: 'space-between', flexShrink: 0, backgroundColor: '#0c0b0daa' }}>
          <text style={{ color: '#ffffffd1', fontSize: 18 }}>{titleForRoute(state.route, t)}</text>
          <div style={{ ...row, gap: 2, height: 36, padding: 3, borderWidth: 1, borderColor: '#ffffff14', borderRadius: 10, backgroundColor: '#03030494' }}>
            <WindowControl label={t('Minimize')} icon="minimize" onClick={() => renderer.minimizeWindow?.()} />
            <WindowControl label={t('Maximize')} icon="maximize" onClick={() => renderer.zoomWindow?.()} />
            <WindowControl label={t('Close')} icon="close" danger onClick={() => process.exit(0)} />
          </div>
        </div>
        <div style={{ flexGrow: 1, minHeight: 0, minWidth: 0, overflowY: 'scroll',
          background: { type: 'linear-gradient', angle: 180, stops: [{ color: '#06060814', position: 0 }, { color: '#06060829', position: 1 }] } }}>
          {presentation.error && !presentation.pendingLink && modal?.kind !== 'link' && <div role="alert" style={{ padding: 14, backgroundColor: '#5d2035', margin: 12, borderRadius: 10 }}><Label>{t(presentation.error)}</Label><Action onClick={() => features.update({ error: '' })}>{t('Dismiss')}</Action></div>}
          {state.error && <div role="alert" style={{ padding: 14, backgroundColor: '#5d2035', margin: 12, borderRadius: 10 }}><Label>{state.error}</Label></div>}
          {!snapshot ? <Empty title={t("Backend unavailable")}>{t("Restart the preview after building the native host.")}</Empty> : <>
            {state.route === 'home' && <Home snapshot={snapshot} attach={attach} />}
            {state.route === 'library' && <Library managed={managed} model={model} searchRef={searchRef} snapshot={snapshot} show={item => setModal({ kind: 'mod', item })} attach={attach} />}
            {state.route === 'installations' && <Installations model={model} snapshot={snapshot} show={item => setModal({ kind: 'installation', item })} attach={attach} />}
            {state.route === 'shop' && <ShopView features={features} model={model} searchRef={searchRef} chooseGame={() => setModal({ kind: 'games' })} goHome={() => model.navigate('home')} />}
            {state.route === 'themes' && <ThemePaletteView model={model} features={features} snapshot={snapshot} busy={busy} />}
            {state.route === 'settings' && <OptionsView model={model} features={features} updater={updater} snapshot={snapshot} prefs={prefs} theme={theme} busy={busy} overrides={overrides} attach={attach} openLink={() => { features.update({ error: '' }); setModal({ kind: 'link' }); }} />}
            {state.route === 'credits' && <CreditsView />}
          </>}
        </div>
      </div>
    </div>
    {modal && modal.kind !== 'link' && <InfoDialog close={() => setModal(null)}
      title={modal.kind === 'mod' || modal.kind === 'installation' ? modal.item.name :
        modal.kind === 'help' ? t("Keyboard shortcuts") : modal.kind === 'games' ? t("Choose a game") : modal.kind === 'detach' ? t("Disconnect this profile?") : t("Deltamod · GPUIX preview")}
      description={modal.kind === 'mod' ? modal.item.description || t("No description is available.") :
        modal.kind === 'installation' ? modal.item.path : modal.kind === 'detach' ? t("This clears the preview library and session selection. No files are deleted or modified.") :
        modal.kind === 'games' ? t("Games come from Deltamod's packaged catalogue, not arbitrary URLs.") :
        modal.kind === 'help' ? t("Use Cmd on macOS and Ctrl on Windows/Linux.") : t("React and GPUIX with a separate Rust domain host. No Tauri window or WebView is started.")}>
      {modal.kind === 'mod' && <><Chip>{t(`format.${modal.item.format}`)}</Chip><Label muted>{t("Enable, remove, import and patch actions are deliberately unavailable until transactional parity is verified.")}</Label></>}
      {modal.kind === 'installation' && <><Label>{modal.item.gameId}</Label><Label muted>{t("The saved game path is shown without probing or modifying it.")}</Label></>}
      {modal.kind === 'about' && <Label muted>{t("Experimental, not a replacement release. Tauri remains the production application.")}</Label>}
      {modal.kind === 'help' && <>
        <Label>{t("Ctrl/Cmd + 1–6: switch screens")}</Label><Label>{t("Alt + Left/Right: back/forward")}</Label>
        <Label>{t("Ctrl/Cmd + F: focus search")}</Label><Label>{t("Ctrl/Cmd + R: refresh profile")}</Label>
        <Label>{t("Ctrl/Cmd + Shift + O: attach profile")}</Label><Label>{t("F1: shortcuts · Escape: close dialog")}</Label>
        <Label muted>{t("Tab stays inside an open dialog. Held keys do not repeat application shortcuts.")}</Label>
      </>}
      {modal.kind === 'detach' && <Action testId="confirm-detach-profile" disabled={busy} primary onClick={() => {
        void model.detachProfile().then(done => { if (done) setModal(null); });
      }}>{t("Disconnect profile")}</Action>}
      {modal.kind === 'games' && <virtual-list estimatedItemHeight={64} style={{ height: 290 }}>
        {snapshot?.games.map(game => <div key={game.id} style={{ ...row, justifyContent: 'space-between', padding: 10 }}>
          <Label>{game.name}</Label><Action testId={`shop-game-${game.id}`} disabled={busy || !game.gamebanana} primary={state.shop.gameId === game.id}
            onClick={() => { model.setShopGame(game.id); setModal(null); }}>{game.gamebanana ? t("Browse") : t("Unavailable")}</Action>
        </div>)}
      </virtual-list>}
    </InfoDialog>}
    <ModDetailDialog features={features} />
    {(modal?.kind === 'link' || presentation.pendingLink) && <LinkDialog features={features} disabled={busy} close={() => setModal(null)} />}
    <ProtocolImportDialog runtime={managed} onLaunch={itemId => {
      managed.dismissProtocol();
      void features.openDetail(String(itemId));
    }} />
  </Palette.Provider>;
}
function Home({ snapshot, attach }: { snapshot: Snapshot; attach: () => Promise<void> }) {
  const t = useMessages();
  const [sort, setSort] = useState<'name' | 'enabled'>('name');
  const mods = snapshot.mods.slice().sort((a, b) => {
    if (sort === 'enabled') {
      const rank = (value: boolean | null) => value === true ? 0 : value === false ? 1 : 2;
      const delta = rank(a.enabled) - rank(b.enabled);
      if (delta) return delta;
    }
    return a.name.localeCompare(b.name, undefined, { sensitivity: 'base' }) || a.id.localeCompare(b.id);
  });
  return <Page testId="home-ready" title={t("Mods")} subtitle={t("Select the mods to apply before launching the current installation.")}>
    <div style={{ ...row, justifyContent: 'space-between', flexShrink: 0 }}>
      <div style={row}><Label muted>{snapshot.sourceAttached ? t('{count} mods in the profile', { count: mods.length }) : t('No profile attached')}</Label>
        <Label muted>{t('Sort by')}</Label><Action testId="main-sort" onClick={() => setSort(value => value === 'name' ? 'enabled' : 'name')}>{sort === 'name' ? t('Name A–Z') : t('Enabled first')}</Action></div>
      <div style={row}>
        <Action ariaLabel={t('Import a mod package')} disabled>{t('Import')}</Action>
        <Action ariaLabel={t('Apply selected mods and launch')} disabled primary>{t('Apply and launch')}</Action>
      </div>
    </div>
    {!snapshot.sourceAttached ? <GlassPanel style={{ padding: 28 }}>
      <Label size={20} bold>{t('No profile attached')}</Label>
      <Label muted>{t('Choose a Deltamod data folder to load the same profile-wide mod list used by the Tauri application.')}</Label>
      <Action primary onClick={() => void attach()}>{t('Choose profile')}</Action>
    </GlassPanel> : mods.length === 0 ? <Empty title={t('No mods found')}>{t('Import mods in the Tauri application, then reopen this read-only preview.')}</Empty>
      : <virtual-list estimatedItemHeight={112} style={{ flexGrow: 1, minHeight: 0 }}>
        {mods.map(mod => <div key={`${mod.format}:${mod.id}`} testId={`main-mod-${mod.id}`} style={{ paddingBottom: 10 }}>
          <GlassPanel style={{ ...row, padding: 14, justifyContent: 'space-between' }}>
            <div style={{ ...row, minWidth: 0, flexGrow: 1 }}>
              <ModArtwork name={mod.name} />
              <div style={{ ...column, gap: 5, minWidth: 0 }}>
                <Label size={18} bold>{mod.name}</Label>
                <Label muted size={13}>{mod.description || t('No description is available.')}</Label>
                <div style={row}><Chip active={mod.enabled === true}>{mod.enabled === null ? t('State unavailable') : mod.enabled ? t('Enabled') : t('Disabled')}</Chip><Label muted size={12}>{t(`format.${mod.format}`)}</Label></div>
              </div>
            </div>
            <Action disabled ariaLabel={t('Enable {name}', { name: mod.name })}>{mod.enabled === true ? t('Enabled') : t('Disabled')}</Action>
          </GlassPanel>
        </div>)}
      </virtual-list>}
    {snapshot.warnings.length > 0 && <GlassPanel><Label bold>{t('Some data needs attention')}</Label>{snapshot.warnings.map((warning, i) => <Label key={i} muted>{warning}</Label>)}</GlassPanel>}
  </Page>;
}
function Library({ managed, model, snapshot, show, attach, searchRef }: { managed: ManagedRuntime; model: AppModel; snapshot: Snapshot; show: (mod: Mod) => void; attach: () => Promise<void>; searchRef: RefObject<PublicInstance | null> }) {
  const t = useMessages();
  const { library } = useSyncExternalStore(model.subscribe, model.getSnapshot);
  const mods = useMemo(() => queryMods(snapshot.mods, library), [snapshot.mods, library]);
  const formats: LibraryQuery['format'][] = ['all', 'runtime', 'legacy packet'];
  const sorts: LibraryQuery['sort'][] = ['name-asc', 'name-desc', 'enabled-first'];
  return <Page title={t("Installed mods")} subtitle={t("Installed packages are tracked by the transactional lifecycle.")}>
    <ManagedLibraryPanel runtime={managed} />
    <input role="searchbox" aria-label={t("Search name, description or ID")} ref={searchRef} testId="library-search" value={library.query} placeholder={t("Search name, description or ID")} onChange={(event: EventPayload) => model.setLibrary({ query: event.value || '' })}
      style={{ height: 44, padding: 12, borderRadius: 12, backgroundColor: '#231c2b', color: colors.text, fontSize: 14 }} />
    <div style={{ ...column, gap: 8 }}>
      <div style={row}>{(['all', 'enabled', 'disabled', 'unknown'] as const).map(status =>
        <Action key={status} testId={`library-status-${status}`} primary={library.status === status} onClick={() => model.setLibrary({ status })}>
          {status === 'unknown' ? t("Unknown state") : status === 'all' ? t("All states") : status === 'enabled' ? t("Enabled") : t("Disabled")}
        </Action>)}</div>
      <div style={row}>
        <Action testId="library-format" onClick={() => model.setLibrary({ format: formats[(formats.indexOf(library.format) + 1) % formats.length]! })}>{t('Format: {format}', { format: t(`format.${library.format}`) })}</Action>
        <Action testId="library-sort" onClick={() => model.setLibrary({ sort: sorts[(sorts.indexOf(library.sort) + 1) % sorts.length]! })}>
          {library.sort === 'name-asc' ? t("Name A–Z") : library.sort === 'name-desc' ? t("Name Z–A") : t("Enabled first")}
        </Action>
        <Action testId="library-reset" onClick={() => model.setLibrary(DEFAULT_LIBRARY)}>{t("Reset")}</Action>
        <Label muted>{t('{visible} of {total}', { visible: mods.length, total: snapshot.mods.length })}</Label>
      </div>
    </div>
    {!snapshot.sourceAttached ? <><div testId="profile-detached"><Empty title={t("No profile attached")}>{t("Attach your Deltamod data folder to inspect its library.")}</Empty></div><Action onClick={() => void attach()}>{t("Choose profile")}</Action></>
      : mods.length === 0 ? <Empty title={t("No matching mods")}>{t("Try another search, or import mods in the current Tauri application.")}</Empty>
      : <virtual-list estimatedItemHeight={96} style={{ flexGrow: 1, minHeight: 0 }}>{mods.map((mod, i) => <div key={`${mod.format}:${mod.id}:${i}`} testId={`library-mod-${mod.id}`} style={{ paddingBottom: 10 }}>
        <GlassPanel style={{ ...row, justifyContent: 'space-between', padding: 16 }}><div style={{ ...row, flexGrow: 1, minWidth: 0 }}><ModArtwork name={mod.name} size={64} /><div style={{ ...column, gap: 7, flexGrow: 1, minWidth: 0 }}><Label bold>{mod.name}</Label>
           <div style={row}><Chip active={mod.enabled === true}>{mod.enabled === null ? t("State unavailable") : mod.enabled ? t("Enabled") : t("Disabled")}</Chip><Label muted size={12}>{t(`format.${mod.format}`)}</Label></div></div></div>
          <Action onClick={() => show(mod)}>{t("Details")}</Action>
        </GlassPanel></div>)}</virtual-list>}
  </Page>;
}
function Installations({ model, snapshot, show, attach }: { model: AppModel; snapshot: Snapshot; show: (installation: Installation) => void; attach: () => Promise<void> }) {
  const t = useMessages();
  const busy = model.state.loading || model.state.saving || model.state.shop.status === 'loading';
  return <Page title={t("Installation manager")} subtitle={t("Choose and manage the game installations used by Deltamod.")}>
    {snapshot.installations.length === 0 ? <><Empty title={t("No installations to display")}>{t("Choose a Deltamod data folder containing your configured installations.")}</Empty><Action onClick={() => void attach()}>{t("Choose profile")}</Action></>
      : <virtual-list estimatedItemHeight={100} style={{ flexGrow: 1, minHeight: 0 }}>{snapshot.installations.map(item => <div key={item.id} style={{ paddingBottom: 10 }}><GlassPanel style={{ ...row, justifyContent: 'space-between' }}>
        <div style={column}><Label bold>{item.name || item.gameId}</Label><div style={row}><div testId={item.selected ? `preview-selected-${item.id}` : undefined}><Chip active={item.selected}>{item.selected ? t("Preview selection") : item.current ? t("Tauri current") : t("Installation")}</Chip></div><Label muted size={12}>{item.available === null ? t("Saved path · not checked") : item.available ? t("Folder found") : t("Folder missing")}</Label></div></div>
        <div style={row}><Action testId={`select-installation-${item.id}`} primary={item.selected} disabled={busy || item.selected}
          onClick={() => void model.selectInstallation(item.id)}>{item.selected ? t("Selected") : t("Select")}</Action>
          <Action testId={`browse-installation-${item.id}`} disabled={busy} onClick={() => {
            void model.selectInstallation(item.id).then(done => { if (done) model.navigate('shop'); });
          }}>{t("Browse mods")}</Action><Action onClick={() => show(item)}>{t("Details")}</Action></div>
      </GlassPanel></div>)}</virtual-list>}
  </Page>;
}
function ShopView({ features, model, searchRef, chooseGame, goHome }: { features: DesktopFeatures; model: AppModel; searchRef: RefObject<PublicInstance | null>; chooseGame: () => void; goHome: () => void }) {
  const t = useMessages();
  const { shop, snapshot, loading } = useSyncExternalStore(model.subscribe, model.getSnapshot);
  const [query, setQuery] = useState(shop.query);
  const [contentFilter, setContentFilter] = useState<'all' | 'unrated' | 'rated'>('all');
  useEffect(() => { setQuery(shop.query); }, [shop.gameId, shop.query]);
  const game = snapshot?.games.find(item => item.id === shop.gameId);
  return <Page title={t("Mod Shop")} subtitle={t('{game} · GameBanana. Powered by the existing Rust network runtime.', { game: game?.name || t('Choose a game') })}>
    <div style={row}><Label muted>{t('Game')}</Label><Action testId="shop-game-picker" disabled={loading || shop.status === 'loading'} onClick={chooseGame}>{game?.name || t("Choose game")}</Action>
      <Label muted>{t('Source')}</Label><Action disabled>{t('GameBanana')}</Action>
      <Action ariaLabel={t('Return home')} onClick={goHome}>{t('Home')}</Action></div>
    <div style={{ ...row, justifyContent: 'flex-end' }}><Label muted>{t('Content')}</Label>
      <Action testId="shop-content-filter" onClick={() => setContentFilter(value => value === 'all' ? 'unrated' : value === 'unrated' ? 'rated' : 'all')}>
        {contentFilter === 'all' ? t('Show all') : contentFilter === 'unrated' ? t('Hide content-rated') : t('Only content-rated')}
      </Action></div>
    {!shop.gameId && <Empty title={t("No Mod Shop mapping")}>{t("Choose a supported game from the catalogue. A missing mapping is not replaced with another game's results.")}</Empty>}
    <div style={row}><input role="searchbox" aria-label={t("Search public mods")} ref={searchRef} testId="shop-search" value={query} placeholder={t("Search public mods")} onChange={(event: EventPayload) => setQuery(event.value || '')} onSubmit={() => { if (shop.status !== 'loading') void model.browse(query); }}
      style={{ height: 44, padding: 12, flexGrow: 1, color: colors.text, fontSize: 14, backgroundColor: '#231c2b', borderRadius: 12 }} />
      <Action primary disabled={loading || !shop.gameId || shop.status === 'loading'} onClick={() => void model.browse(query)}>{t("Search")}</Action></div>
    {shop.status === 'loading' && <Label muted>{t("Loading GameBanana...")}</Label>}
    {shop.status === 'error' && <GlassPanel><Label>{shop.error}</Label><Action onClick={() => void model.browse(shop.query, shop.page)}>{t("Retry")}</Action></GlassPanel>}
    {shop.status === 'ready' && shop.items.length === 0 && <Empty title={t("No results")}>{t("Try a different search.")}</Empty>}
    <virtual-list estimatedItemHeight={108} style={{ flexGrow: 1, minHeight: 0 }}>{shop.items.map((item, i) => <div key={`${item.id}:${i}`} style={{ paddingBottom: 10 }}><GlassPanel style={{ ...row, justifyContent: 'space-between' }}>
      <div style={{ ...column, gap: 6, minWidth: 0, flexGrow: 1 }}><Label bold>{item.name}</Label><Label muted size={12}>{item.author || t("GameBanana")}</Label></div>
      <Action testId={`shop-detail-${item.id}`} onClick={() => void features.openDetail(item.id)}>{t("View mod")}</Action>
    </GlassPanel></div>)}</virtual-list>
    <div style={{ ...row, justifyContent: 'space-between' }}><Label muted>{t('Page {page} · Downloads and account login remain in Tauri.', { page: shop.page })}</Label><div style={row}>
      <Action disabled={loading || shop.status !== 'ready' || shop.page <= 1} onClick={() => void model.browse(shop.query, shop.page - 1)}>{t("Previous")}</Action>
      <Action disabled={loading || shop.status !== 'ready' || !shop.hasMore || shop.page >= 100} onClick={() => void model.browse(shop.query, shop.page + 1)}>{t("Next")}</Action>
    </div></div>
  </Page>;
}
