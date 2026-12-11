async function makeGlyphs(jsonArr) {
    var glyphContainer = document.querySelector('.glyph');
    glyphContainer.innerHTML = '';

    jsonArr.forEach(glyph => {
        var glyphIconElement = document.createElement('span');
        glyphIconElement.classList.add('material-symbols-outlined');
        glyphIconElement.innerText = glyph.icon;

        var glyphDescElement = document.createElement('span');
        window.Localization.bindText(glyphDescElement, glyph.description);

        glyphContainer.appendChild(glyphIconElement);
        glyphContainer.appendChild(glyphDescElement);
    });
}

async function reapplyHAStyles() {
    var alignment = localStorage.getItem('alertAlignment') || 'Bottom';
    if (!localStorage.getItem('alertAlignment')) {
        localStorage.setItem('alertAlignment', alignment);
    }
    var haDynamicStyle = document.getElementById('haDynamicStyle');
    if (!haDynamicStyle) {
        haDynamicStyle = document.createElement('style');
        haDynamicStyle.id = 'haDynamicStyle';
        document.head.appendChild(haDynamicStyle);
    }
    haDynamicStyle.innerHTML = await fetch('./haAlignments/' + alignment + '.css').then(res => res.text());
}

/**
 * Prompts the user to leave Controller Mode.
 */
async function promptLeaveCMode() {
    htmlAlert(
        shellText("Exit controller mode"),
        shellText("Are you sure you want to exit controller mode? If you exit controller mode, Deltamod will close."),
        [
            { text: shellText("Yes"), resolveWith: true },
            { text: shellText("No"), resolveWith: false }
        ],
        'stadia_controller'
    ).then(async (result) => {
        if (result) {
            await window.deltamodBackend.invoke('cmode-off', []);
        }
    });
}

/**
 * Plays the "rew" SFX.
 */
async function rew() {
    if (await window.deltamodBackend.invoke('getUniqueFlag', ["SFX"]) === false) {
        return;
    }
    var a = new Audio();
    a.src = 'audio/rew.mp3';
    a.play();
}

/**
 * Brightens an RGB color by a specified amount.
 */
function brightenColor(r, g, b, amount) {
    r = Math.min(255, r + amount);
    g = Math.min(255, g + amount);
    b = Math.min(255, b + amount);
    return `rgb(${r}, ${g}, ${b})`;
}

// Window Management
function toggleFullscreen() { window.deltamodBackend.invoke('toggleFullscreen', []); }
function toggleMinimize() { window.deltamodBackend.invoke('minimizeMe', []); }
function closeCommunity() {
    window.deltamodBackend.invoke('quitCommunityForEasterEgg', []).catch(() => window.close());
}
function genbtnstyles() { /* deprecated */ }

// Play rewind SFX on specific preload trigger
window.preloadAPI.onWRA(() => rew());

function error() {
    fetch('http://google.com'); // Force an error trigger if used in a specific context
}

function disableElem(elem) {
    if (!elem) return;
    elem.style.pointerEvents = 'none';
    elem.style.opacity = '0';
}
function enableElem(elem) {
    if (!elem) return;
    elem.style.pointerEvents = 'auto';
    elem.style.opacity = '1';
}

/**
 * ==========================================
 * Custom HTML Alert System
 * ==========================================
 */
let alertQueue = Promise.resolve();
var isAlertShowing = false;

async function htmlAlert(title, message, buttons, specialIcon = 'info') {
    // Chain both success and rejection so one dismissed alert never strands the queue.
    const open = () => htmlAlertRaw(title, message, buttons, specialIcon);
    const result = alertQueue.then(open, open);
    alertQueue = result.catch(() => {});
    return result;
}

/** Preserve the existing themed/aligned alert while fixing lifecycle and keyboard use. */
async function htmlAlertRaw(title, message, buttons, specialIcon = 'info') {
    const choices = Array.isArray(buttons) && buttons.length ? buttons : [{ text: () => shellText("OK"), resolveWith: 'ok' }];
    const resolveText = value => String((typeof value === 'function' ? value() : value) ?? '');
    const bindAlertText = (element, value) => {
        // Literal strings may be provider diagnostics or user content. Only an
        // explicit app-owned renderer opts into live localization.
        element.dataset.userContent = '';
        if (typeof value === 'function' && window.Localization?.bindComputed) {
            window.Localization.bindComputed(element, () => resolveText(value));
        } else element.textContent = resolveText(value);
    };
    const has = (choice, key) => Object.prototype.hasOwnProperty.call(choice, key);
    const settle = async choice => {
        if (has(choice, 'rejectWith')) throw choice.rejectWith;
        if (has(choice, 'resolveWith')) return choice.resolveWith;
        if (choice.onClick) choice.onClick();
        return undefined;
    };
    isAlertShowing = true;
    try {
        if (localStorage.getItem('alertAlignment') === 'Separate'
            && window.deltamodBackend.isCommandAvailable('htmlAlert_outwin')) {
            // The native contract needs labels and returns a choice index.
            // Keep callbacks and settlement values in this renderer only.
            const nativeChoices = choices.map(choice => ({ text: resolveText(choice.text) }));
            const index = await window.deltamodBackend.invoke('htmlAlert_outwin', [resolveText(title), resolveText(message), nativeChoices]);
            const selected = choices[index];
            if (!selected) throw new Error('Alert closed without a selection');
            return await settle(selected);
        }
        const alertMain = document.querySelector('.alertMain');
        const alertMsgR = alertMain.querySelector('.alertMsg');
        const previousFocus = document.activeElement;
        const animationDuration = prefersReducedMotion() ? 0 : MOTION.standard;
        const animationSeconds = animationDuration / 1000;
        const content = document.createElement('div');
        const heading = document.createElement('h1');
        heading.id = 'community-alert-title';
        bindAlertText(heading, title);
        const copy = document.createElement('p');
        copy.id = 'community-alert-description';
        bindAlertText(copy, message);
        copy.style.whiteSpace = 'pre-line';
        const controls = document.createElement('div');
        controls.className = 'alertButtons';
        content.append(heading, copy, controls);
        const bigIcon = document.createElement('span');
        bigIcon.className = 'material-symbols-outlined alertBigIcon';
        bigIcon.textContent = specialIcon;
        bigIcon.setAttribute('aria-hidden', 'true');
        alertMsgR.replaceChildren(content, bigIcon);
        alertMsgR.setAttribute('role', 'alertdialog');
        alertMsgR.setAttribute('aria-modal', 'true');
        alertMsgR.setAttribute('aria-labelledby', heading.id);
        alertMsgR.setAttribute('aria-describedby', copy.id);
        alertMsgR.tabIndex = -1;
        const background = [...document.body.children].filter(node => node !== alertMain
            && !['SCRIPT', 'STYLE', 'LINK'].includes(node.tagName));
        const inertState = background.map(node => [node, node.inert]);
        background.forEach(node => { node.inert = true; });
        const sfx = source => {
            // Audio is feedback, never a prerequisite for opening/closing a dialog.
            Promise.resolve().then(() => window.deltamodBackend.invoke('getUniqueFlag', ['SFX']))
                .then(enabled => { if (enabled) return new Audio(source).play(); }).catch(() => {});
        };
        let selected;
        let onKey;
        try {
            const selection = new Promise(resolve => {
                let closing = false;
                const close = choice => {
                    if (closing) return;
                    closing = true;
                    [...controls.children].forEach(button => { button.disabled = true; });
                    alertMsgR.style.animation = animationDuration
                        ? `${animationSeconds}s alertFadeOut ${MOTION.easeIn} forwards` : 'none';
                    sfx('audio/booow.mp3');
                    setTimeout(() => resolve(choice), animationDuration);
                };
                choices.forEach(choice => {
                    const button = document.createElement('button');
                    button.type = 'button';
                    bindAlertText(button, choice.text);
                    button.addEventListener('click', () => close(choice));
                    controls.append(button);
                });
                onKey = event => {
                    if (event.key === 'Escape') {
                        // Escape must not accidentally accept a destructive action.
                        const cancel = choices.find(choice => has(choice, 'rejectWith'));
                        if (cancel) { event.preventDefault(); event.stopPropagation(); close(cancel); }
                    }
                    if (event.key === 'Tab') {
                        const enabled = [...controls.children].filter(button => !button.disabled);
                        if (!enabled.length) { event.preventDefault(); return; }
                        const first = enabled[0], last = enabled.at(-1);
                        if (event.shiftKey && (document.activeElement === first || !controls.contains(document.activeElement))) {
                            event.preventDefault(); last.focus();
                        } else if (!event.shiftKey && (document.activeElement === last || !controls.contains(document.activeElement))) {
                            event.preventDefault(); first.focus();
                        }
                    }
                };
                alertMain.addEventListener('keydown', onKey);
            });
            alertMain.hidden = false;
            alertMain.style.display = 'flex';
            alertMsgR.style.animation = animationDuration
                ? `${animationSeconds}s alertFadeIn ${MOTION.easeOut} forwards` : 'none';
            // Start on dismissal for confirmation dialogs; retain all original choices.
            const cancelIndex = choices.findIndex(choice => has(choice, 'rejectWith'));
            controls.children[Math.max(0, cancelIndex)].focus({ preventScroll: true });
            sfx('audio/htmlalert.mp3');
            selected = await selection;
        } finally {
            alertMain.removeEventListener('keydown', onKey);
            alertMain.hidden = true;
            alertMain.style.display = 'none';
            alertMsgR.style.animation = 'none';
            window.Localization?.release?.(content);
            alertMsgR.replaceChildren();
            inertState.forEach(([node, inert]) => { node.inert = inert; });
            if (previousFocus?.isConnected && !previousFocus.inert) previousFocus.focus({ preventScroll: true });
        }
        return await settle(selected);
    } finally {
        isAlertShowing = false;
    }
}

function credits(funny) {
    page('credits');
}

/**
 * ==========================================
 * Preload API Listeners (Updates, Logging)
 * ==========================================
 */
window.preloadAPI.onUpdateAvailable((info) => {
    console.log('Update available:', info.version);
    update = true;
    window.ustack = {};
    window.ustack.updateInfo = info;

    htmlAlert(
        shellText("Update available"),
        shellText("A new version of Deltamod Community ({0}) is available. Download and install it?", info.version),
        [
            { text: shellText("Yes"), resolveWith: "a" },
            { text: shellText("No"), rejectWith: "a" }
        ],
        'update'
    ).then(async () => {
        try {
            await window.deltamodBackend.invoke('start-update', []);
        } catch (error) {
            // Installation failure is not a user rejection of the initial offer.
            window.deltamodUpdateNotice?.failure(shellText("The update did not finish. Check the update notice, then try again."));
            console.error('Update failed:', error);
        }
    }, async () => {
        try { await window.deltamodBackend.invoke('ignore-update', []); }
        catch (error) { console.error('Unable to dismiss update:', error); }
    });
});

window.preloadAPI.onDLMODProgress((info) => window.currentPageStack.dlmod && window.currentPageStack.dlmod(info));
window.preloadAPI.onProtocolDownloadProgress((info) => window.currentPageStack.onDLP && window.currentPageStack.onDLP(info.percentage));
window.preloadAPI.onProfileImportProgress((info) => window.currentPageStack.profileImportProgress && window.currentPageStack.profileImportProgress(info));
window.preloadAPI.onHashProgress((info) => window.currentPageStack.hashProgress && window.currentPageStack.hashProgress(info));
window.preloadAPI.onRefresh(() => page(pageN));
window.preloadAPI.onFinishedPatch(() => window.currentPageStack.fp && window.currentPageStack.fp());
window.preloadAPI.onGPL((message) => window.currentPageStack.gpl && window.currentPageStack.gpl(message));
window.preloadAPI.onPage((title) => page(title));
window.preloadAPI.onAudio((stat) => stat ? openAudio() : closeAudio());
window.preloadAPI.onLeaveControllerMode(() => promptLeaveCMode());

function sanitizeHTML(str) {
    var temp = document.createElement('div');
    temp.textContent = str;
    return temp.innerHTML;
}

function formatBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes < 0) return shellText("Unknown space requirement");
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
        value /= 1024;
        unit += 1;
    }
    return `${window.Localization?.number(value, { maximumFractionDigits: unit === 0 ? 0 : 1 }) ?? value.toFixed(unit === 0 ? 0 : 1)} ${units[unit]}`;
}

async function offerOfficialProfileImport() {
    try {
        const summary = await window.communityAPI.profile.summary();
        if (!summary.exists || summary.previousImport || localStorage.getItem('communityMigrationPromptDismissed') === 'true') {
            return false;
        }

        const choice = await htmlAlert(
            shellText("Import your Deltamod data"),
            shellText("Deltamod {0} was found. Installations: {1}; mods: {2}; custom themes: {3}. A separate Community copy needs {4}. Official Deltamod data will remain unchanged.", summary.version || '', window.Localization.number(summary.installations), window.Localization.number(summary.mods), window.Localization.number(summary.themes), formatBytes(summary.totalBytes)),
            [
                { text: shellText("Review and import"), resolveWith: 'import' },
                { text: shellText("Later"), resolveWith: 'later' }
            ],
            'database'
        );

        if (choice === 'import') {
            window._pageArguments = { cat: 'data' };
            await page('options');
            return true;
        }

        localStorage.setItem('communityMigrationPromptDismissed', 'true');
    } catch (error) {
        console.warn('Could not inspect the official Deltamod profile:', error.message || error);
    }
    return false;
}

// Override console methods to forward logs to the native backend
console.log = function(...args) { window.deltamodBackend.invoke('log', [args.join(' '), 'LOG', pageN]); };
console.warn = function(...args) { window.deltamodBackend.invoke('log', [args.join(' '), 'WARN', pageN]); };
console.error = function(...args) { window.deltamodBackend.invoke('log', [args.join(' '), 'ERROR', pageN]); };
console.info = function(...args) { window.deltamodBackend.invoke('log', [args.join(' '), 'INFO', pageN]); };

function uppercaseFirst(string) {
    return string.charAt(0).toUpperCase() + string.slice(1);
}

function adaptForIcons(element) {
    element.style.display = 'flex';
    element.style.alignItems = 'left';
    element.style.gap = '5px';
    element.style.justifyContent = 'left';
    return element;
}

function icon(name, fontSize) {
    return `<span class="material-symbols-outlined" style="font-size: ${fontSize}">${name}</span>`;
}

async function invokeOptional(channel, data, fallback) {
    return window.deltamodBackend.invokeOptional(channel, data, fallback);
}

async function signalBenchmarkReadiness() {
    if (
        pageN !== 'main'
        || document.documentElement.classList.contains('deltamod-route-pending')
        || !window.deltamodBackend.isCommandAvailable('benchmark:rendererReady')
    ) return false;
    return window.deltamodBackend.invoke('benchmark:rendererReady', [{
        page: 'main',
        routeGuardCleared: true
    }]);
}

window.addEventListener('deltamod-route-ready', () => {
    signalBenchmarkReadiness().catch(() => {});
});

// The React boot overlay is optional so the vanilla renderer remains usable if
// a development build is missing the generated bundle. These helpers also keep
// loading milestones in one place instead of coupling page code to React.
function bootProgress(progress, status) {
    window.DeltamodBoot?.setProgress(progress, status);
}

function bootTheme(themeConfig) {
    if (!themeConfig) return;
    window.DeltamodBoot?.setTheme({
        themeColor: themeConfig.color,
        soulColor: themeConfig.soulColor || themeConfig.color,
        backgroundImage: themeConfig.background
            ? themeAssetUrl(themeConfig, 'img', themeConfig.background)
            : undefined,
        backgroundVideo: themeConfig.backgroundVideo ? themeVideoUrl(themeConfig) : undefined,
        readyAtVideoTime: Number.isFinite(themeConfig.bootSyncTime)
            ? themeConfig.bootSyncTime
            : undefined,
    });
}

function finishBoot() {
    window.DeltamodBoot?.finish();
}

/**
 * ==========================================
 * Theme & Audio Rendering
 * ==========================================
 */

/**
 * Refreshes the application theme and applies background/music.
 * @param {boolean} refreshAudio - Whether to also reload and play the main theme song.
 */
async function themeRefresh(refreshAudio = true) {
    const themeName = await window.deltamodBackend.invoke('getTheme', []);
    const themePath = `data/${themeName}.theme.json`;
    let response;
    let builtIn = false;
    let runtimeLayout = false;
    try {
        response = await fetch(window.deltamodBackend.assetUrl('theme', themePath));
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
    } catch (error) {
        try {
            response = await fetch(window.deltamodBackend.assetUrl('theme', `${themeName}/theme.json`));
            if (!response.ok) throw new Error(`HTTP ${response.status}`);
            runtimeLayout = true;
        } catch {
            response = await fetch(window.deltamodBackend.assetUrl('app', `web/themes/${themePath}`));
            if (!response.ok) throw error;
            builtIn = true;
        }
    }
    theme = await response.json();
    theme.builtIn = builtIn;
    theme.runtimeLayout = runtimeLayout;
    if (runtimeLayout) {
        theme.background = theme.background || theme.icon;
        theme.mainSong = theme.mainSong || theme.music;
        theme.description = theme.description || shellText("Custom theme");
        theme.musicTrack = theme.musicTrack || (theme.mainSong ? shellText("Custom audio") : shellText("No custom audio"));
        theme.color = theme.color || 'rgb(205, 68, 81)';
        theme.soulColor = theme.soulColor || '#FF0000';
    }
    await prepareThemeTransition(theme);
    bootTheme(activeThemeVisualConfig());
    applyThemeBackground();
    applyThemeStyles(theme);
    if (themeTransitionCompleted) {
        applyRoaringKnightPalette(true);
    }
    // The seasonal layer stays hidden until these CSS variables contain the
    // active theme, preventing a default-color flash during startup or swaps.
    window.SeasonalEvents?.setThemeReady(true);
    const visualTheme = activeThemeVisualConfig();
    window.ThemeSprites?.apply(visualTheme.soulColor || visualTheme.color, document).catch(error => {
        console.warn('Unable to recolor theme sprites:', error);
    });
    window.ThemeSprites?.applyAppIcon(visualTheme, window.deltamodBackend).catch(error => {
        console.warn('Unable to update the themed application icon:', error);
    });

    if (refreshAudio) {
        const shouldPlayAudio = await window.deltamodBackend.invoke('getUniqueFlag', ["AUDIO"]);
        if (themeUsesIntegratedVideoAudio()) {
            releaseAudioBuffer();
            setThemeVideoAudioEnabled(shouldPlayAudio);
        } else if (shouldPlayAudio && theme.mainSong) {
            audio.loop = true;
            audio.volume = TARGET_MUSIC_VOLUME;
            currentAudio = 'mainTheme.mp3';
            switchMenuAudioSource(themeAssetUrl(theme, 'mus', theme.mainSong));
            await audio.play().catch(() => {});
        } else {
            releaseAudioBuffer();
        }
    }
}

window.preloadAPI.onThemeChange(themeRefresh);
window.ThemeSprites?.observe(() => {
    const visualTheme = activeThemeVisualConfig();
    return visualTheme?.soulColor || visualTheme?.color;
});
