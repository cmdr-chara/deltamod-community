async function setupLanguageWheel() {
    await window.Localization.ready;

    const toggle = document.getElementById('language-wheel-toggle');
    const toggleFlag = document.getElementById('language-wheel-toggle-flag');
    const wheel = document.getElementById('language-wheel');
    const backdrop = document.getElementById('language-wheel-backdrop');
    const sectors = document.getElementById('language-wheel-sectors');
    const options = document.getElementById('language-wheel-options');
    const currentName = document.getElementById('language-wheel-current-name');
    const previousPage = document.getElementById('language-wheel-previous');
    const nextPage = document.getElementById('language-wheel-next');
    const pageStatus = document.getElementById('language-wheel-page');
    const languages = await window.Localization.getLanguages();
    const pageSize = 9;
    const pageCount = Math.ceil(languages.length / pageSize);
    let activePage = 0;
    let visibleLanguages = [];
    let optionButtons = [];
    let sectorPaths = [];
    let allowPointerPreview = false;
    const wheelFlagCodes = Object.freeze({
        en: 'en',
        it: 'it',
        pl: 'pl',
        es: 'es',
        fr: 'fr',
        de: 'de',
        'pt-br': 'br',
        ja: 'jp'
    });
    const svgNamespace = 'http://www.w3.org/2000/svg';
    const sectorDefinitions = document.createElementNS(svgNamespace, 'defs');
    sectors.appendChild(sectorDefinitions);
    let closeTimer = null;
    let isChangingLanguage = false;
    let previewRotation = null;

    const selectedLanguage = () => (
        languages.find(language => language.code === window.Localization.getLanguage())
        || languages[0]
    );

    const wheelFlag = language => (
        wheelFlagCodes[language.code] ? `assets/language-flags/${wheelFlagCodes[language.code]}.svg` : language.flag
    );

    // External SVG roots retain their own aspect-fit behavior inside an <image>.
    // Match that viewport to the asset, then crop the pattern viewBox to each
    // wedge's bounding box. A normalized 1x1 image can leave transparent caps.
    const flagSizes = new Map(await Promise.all(languages.map(language => new Promise(resolve => {
        const image = new Image();
        image.onload = () => resolve([language.code, { width: image.naturalWidth || 1, height: image.naturalHeight || 1 }]);
        image.onerror = () => resolve([language.code, { width: 1, height: 1 }]);
        image.src = wheelFlag(language);
    }))));

    const previewLanguage = language => {
        const previewIndex = visibleLanguages.findIndex(item => item.code === language.code);
        if (previewIndex < 0) return;
        const targetRotation = previewIndex * (360 / visibleLanguages.length);
        if (previewRotation === null) {
            previewRotation = targetRotation;
        } else {
            const currentNormalized = ((previewRotation % 360) + 360) % 360;
            const shortestDelta = (
                ((targetRotation - currentNormalized + 540) % 360) - 180
            );
            previewRotation += shortestDelta;
        }
        if (currentName) { currentName.textContent = language.name; currentName.lang = language.code; currentName.dir = 'auto'; }
        wheel.style.setProperty('--preview-angle', `${previewRotation}deg`);
        optionButtons.forEach(button => {
            button.classList.toggle('is-preview', button.dataset.language === language.code);
        });
        sectorPaths.forEach(path => {
            path.classList.toggle('is-preview', path.dataset.language === language.code);
        });
    };

    const syncLanguageWheel = () => {
        const language = selectedLanguage();
        const selectedPage = Math.floor(languages.indexOf(language) / pageSize);
        const restoreFocus = wheel.contains(document.activeElement) && !wheel.hidden;
        if (!visibleLanguages.length || activePage !== selectedPage) {
            renderPage(selectedPage);
            if (restoreFocus) optionButtons.find(button => button.dataset.language === language.code)?.focus();
        }
        toggleFlag.src = wheelFlag(language);
        previewLanguage(language);

        const changeLabel = window.Localization.t('language_switcher_label', 'Change language');
        toggle.title = changeLabel;
        toggle.setAttribute('aria-label', `${changeLabel}: ${language.name}`);
        wheel.setAttribute('aria-label', changeLabel);
        syncPagination();
        for (const button of optionButtons) {
            button.setAttribute(
                'aria-pressed',
                String(button.dataset.language === language.code)
            );
        }
        sectorPaths.forEach(path => {
            path.classList.toggle('is-current', path.dataset.language === language.code);
        });
    };

    const closeWheel = ({ returnFocus = true, restorePreview = true } = {}) => {
        if (wheel.hidden) return;
        clearTimeout(closeTimer);
        wheel.classList.remove('is-open');
        backdrop.classList.remove('is-open');
        wheel.setAttribute('aria-hidden', 'true');
        toggle.setAttribute('aria-expanded', 'false');

        const finishClose = () => {
            wheel.hidden = true;
            backdrop.hidden = true;
            if (restorePreview) previewLanguage(selectedLanguage());
            if (returnFocus) toggle.focus();
        };

        if (prefersReducedMotion()) {
            finishClose();
        } else {
            closeTimer = setTimeout(finishClose, 230);
        }
    };

    const openWheel = () => {
        clearTimeout(closeTimer);
        wheel.hidden = false;
        backdrop.hidden = false;
        wheel.setAttribute('aria-hidden', 'false');
        toggle.setAttribute('aria-expanded', 'true');
        syncLanguageWheel();

        requestAnimationFrame(() => {
            wheel.classList.add('is-open');
            backdrop.classList.add('is-open');
            const active = optionButtons.find(button => button.getAttribute('aria-pressed') === 'true');
            (active || optionButtons[0])?.focus();
        });
    };

    const focusRelativeOption = (button, direction) => {
        const currentIndex = languages.findIndex(language => language.code === button.dataset.language);
        const nextIndex = (currentIndex + direction + languages.length) % languages.length;
        const targetPage = Math.floor(nextIndex / pageSize);
        if (targetPage !== activePage) renderPage(targetPage);
        optionButtons[nextIndex % pageSize].focus();
    };

    const activateLanguage = async language => {
        if (isChangingLanguage) return;
        if (language.code === window.Localization.getLanguage()) {
            closeWheel();
            return;
        }

        isChangingLanguage = true;
        previewLanguage(language);
        closeWheel({ returnFocus: false, restorePreview: false });
        try {
            await window.Localization.setLanguage(language.code);
            syncLanguageWheel();
            toggle.focus();
        } catch (error) {
            console.error(`Unable to switch language to ${language.code}:`, error);
            openWheel();
        } finally {
            isChangingLanguage = false;
        }
    };

    const polarPoint = (radius, angle) => {
        const radians = angle * (Math.PI / 180);
        return {
            x: 165 + (Math.cos(radians) * radius),
            y: 165 + (Math.sin(radians) * radius)
        };
    };

    const sectorPath = (startAngle, endAngle) => {
        const outerStart = polarPoint(157, startAngle);
        const outerEnd = polarPoint(157, endAngle);
        const innerEnd = polarPoint(68, endAngle);
        const innerStart = polarPoint(68, startAngle);
        return [
            `M ${outerStart.x} ${outerStart.y}`,
            `A 157 157 0 0 1 ${outerEnd.x} ${outerEnd.y}`,
            `L ${innerEnd.x} ${innerEnd.y}`,
            `A 68 68 0 0 0 ${innerStart.x} ${innerStart.y}`,
            'Z'
        ].join(' ');
    };

    const syncPagination = () => {
        const number = value => window.Localization.number?.(value) ?? String(value);
        const status = window.Localization.t('language_page_status', 'Page {0} of {1}', number(activePage + 1), number(pageCount));
        pageStatus.textContent = `${number(activePage + 1)} / ${number(pageCount)}`;
        pageStatus.setAttribute('aria-label', status);
        previousPage.disabled = activePage === 0;
        nextPage.disabled = activePage === pageCount - 1;
        previousPage.setAttribute('aria-label', window.Localization.t('language_previous_page', 'Previous languages'));
        nextPage.setAttribute('aria-label', window.Localization.t('language_next_page', 'More languages'));
        previousPage.title = previousPage.getAttribute('aria-label');
        nextPage.title = nextPage.getAttribute('aria-label');
        wheel.dataset.page = String(activePage + 1);
    };

    const renderPage = page => {
        activePage = Math.max(0, Math.min(pageCount - 1, page));
        visibleLanguages = languages.slice(activePage * pageSize, (activePage + 1) * pageSize);
        // A stationary pointer must not preview a different language when sectors are replaced.
        allowPointerPreview = false;
        optionButtons = [];
        sectorPaths = [];
        sectorDefinitions.replaceChildren();
        sectors.replaceChildren(sectorDefinitions);
        options.replaceChildren();
        previewRotation = null;
        visibleLanguages.forEach((language, index) => {
            const button = document.createElement('button');
            const angle = index * (360 / visibleLanguages.length);
            const buttonRadius = 112;
            const buttonAngle = (angle - 90) * (Math.PI / 180);
            const sector = document.createElementNS(svgNamespace, 'path');
            const pattern = document.createElementNS(svgNamespace, 'pattern');
            const patternImage = document.createElementNS(svgNamespace, 'image');
            const patternId = `language-sector-${language.code.replace(/[^a-z0-9]/gi, '-')}`;

            button.type = 'button';
            button.className = 'language-wheel-option noScaleBTN';
            button.dataset.language = language.code;
            button.title = language.name;
            button.lang = language.code;
            button.dir = 'auto';
            button.setAttribute('aria-label', language.name);
            button.style.setProperty('--wheel-index', String(index));
            button.style.setProperty('--wheel-button-x', `${139 + (Math.cos(buttonAngle) * buttonRadius)}px`);
            button.style.setProperty('--wheel-button-y', `${145 + (Math.sin(buttonAngle) * buttonRadius)}px`);

            sector.classList.add('language-wheel-sector');
            sector.dataset.language = language.code;
            sector.style.fill = `url(#${patternId})`;
            sector.setAttribute('d', sectorPath(
                -90 - 180 / visibleLanguages.length + angle + 1.4,
                -90 + 180 / visibleLanguages.length + angle - 1.4
            ));

            pattern.id = patternId;
            pattern.setAttribute('width', '1');
            pattern.setAttribute('height', '1');
            pattern.setAttribute('patternUnits', 'objectBoundingBox');
            const flagSize = flagSizes.get(language.code);
            pattern.setAttribute('viewBox', `0 0 ${flagSize.width} ${flagSize.height}`);
            pattern.setAttribute('preserveAspectRatio', 'xMidYMid slice');
            patternImage.setAttribute('href', wheelFlag(language));
            patternImage.setAttribute('width', String(flagSize.width));
            patternImage.setAttribute('height', String(flagSize.height));
            pattern.appendChild(patternImage);
            sectorDefinitions.appendChild(pattern);
            sectors.appendChild(sector);
            sectorPaths.push(sector);

            sector.addEventListener('pointerover', () => {
                if (!isChangingLanguage && allowPointerPreview) previewLanguage(language);
            });
            sector.addEventListener('click', () => activateLanguage(language));
            button.addEventListener('pointerover', () => {
                if (!isChangingLanguage && allowPointerPreview) previewLanguage(language);
            });
            button.addEventListener('focus', () => previewLanguage(language));
            button.addEventListener('click', () => activateLanguage(language));
            button.addEventListener('keydown', event => {
                if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
                    event.preventDefault();
                    focusRelativeOption(button, event.key === 'ArrowRight' && document.documentElement.dir === 'rtl' ? -1 : 1);
                } else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
                    event.preventDefault();
                    focusRelativeOption(button, event.key === 'ArrowLeft' && document.documentElement.dir === 'rtl' ? 1 : -1);
                } else if (event.key === 'Home') {
                    event.preventDefault();
                    renderPage(0);
                    optionButtons[0].focus();
                } else if (event.key === 'End') {
                    event.preventDefault();
                    renderPage(pageCount - 1);
                    optionButtons[optionButtons.length - 1].focus();
                } else if (event.key === 'PageUp' || event.key === 'PageDown') {
                    event.preventDefault();
                    changePage(event.key === 'PageDown' ? 1 : -1, index);
                } else if (event.key === 'Escape') {
                    event.preventDefault();
                    closeWheel();
                }
            });

            optionButtons.push(button);
            options.appendChild(button);
        });
        const selected = selectedLanguage();
        optionButtons.forEach(button => button.setAttribute('aria-pressed', String(button.dataset.language === selected.code)));
        sectorPaths.forEach(path => path.classList.toggle('is-current', path.dataset.language === selected.code));
        syncPagination();
    };

    const changePage = (direction, focusIndex = 0) => {
        const targetPage = Math.max(0, Math.min(pageCount - 1, activePage + direction));
        if (targetPage === activePage || isChangingLanguage) return;
        renderPage(targetPage);
        const selected = selectedLanguage();
        const preview = visibleLanguages.find(language => language.code === selected.code) || visibleLanguages[0];
        previewLanguage(preview);
        optionButtons[Math.min(focusIndex, optionButtons.length - 1)]?.focus();
    };

    previousPage.addEventListener('click', () => changePage(-1));
    nextPage.addEventListener('click', () => changePage(1));
    wheel.addEventListener('pointermove', event => {
        if (!event.movementX && !event.movementY) return;
        allowPointerPreview = true;
        const code = event.target.closest('.language-wheel-sector, .language-wheel-option')?.dataset.language;
        const language = visibleLanguages.find(item => item.code === code);
        if (language && !isChangingLanguage) previewLanguage(language);
    });

    toggle.addEventListener('click', () => {
        if (toggle.getAttribute('aria-expanded') === 'true') closeWheel();
        else openWheel();
    });
    wheel.addEventListener('pointerleave', () => {
        if (!isChangingLanguage) {
            const selected = selectedLanguage();
            previewLanguage(visibleLanguages.find(language => language.code === selected.code) || visibleLanguages[0]);
        }
    });
    backdrop.addEventListener('click', () => closeWheel());
    window.addEventListener('keydown', event => {
        if (event.key === 'Tab' && !wheel.hidden) {
            const controls = [...wheel.querySelectorAll('button:not(:disabled)')];
            const first = controls[0], last = controls.at(-1);
            if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last.focus(); }
            else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first.focus(); }
        }
        if ((event.key === 'PageUp' || event.key === 'PageDown') && !wheel.hidden && !event.defaultPrevented) {
            event.preventDefault();
            changePage(event.key === 'PageDown' ? 1 : -1);
        }
        if (event.key === 'Escape' && !wheel.hidden) {
            event.preventDefault();
            closeWheel();
        }
    });
    window.addEventListener('deltamod-language-change', syncLanguageWheel);

    syncLanguageWheel();
}

/**
 * ==========================================
 * Initialization Boot Sequence
 * ==========================================
 */
(async function() {
    bootProgress(0.03, shellText("Starting local runtime"));
    await reapplyHAStyles();
    bootProgress(0.09, shellText("Loading interface styles"));

    cmode = await window.deltamodBackend.invoke('isCMode', []);
    bootProgress(0.15, shellText("Checking controller mode"));

    var ribbon = document.querySelectorAll('.sidebar-button');
    ribbon.forEach(r => {
        r.addEventListener('click', () => {
            const target = r.getAttribute('data-page');
            if (
                r.getAttribute('data-disabled') === 'true' ||
                target === pageN ||
                target === activePageNavigation ||
                target === queuedPageNavigation?.target
            ) {
                return;
            }
            page(target).catch(error => {
                console.error('Unable to navigate from the sidebar:', error);
            });
        });
    });

    // Initialize Theme prior to initial page loads
    await themeRefresh(false);
    bootProgress(0.28, shellText("Applying active theme"));
    await setupLanguageWheel();
    bootProgress(0.38, shellText("Preparing language services"));

    // Setup Controller Mode visual adjustments
    if (cmode) {
        document.body.style.zoom = '120%';
        document.querySelector('.glyph').style.display = 'flex';
        document.querySelector('.minimize-button').style.display = 'none';
        document.querySelector('.maximize-button').style.display = 'none';

        makeGlyphs([
            { icon: 'game_stick_left', description: shellText("Move cursor") },
            { icon: 'game_stick_right', description: shellText("Scroll") },
            { icon: 'cancel', description: shellText("Click") },
            { icon: 'square_circle', description: shellText("Right click") },
        ]);

        if (!localStorage.getItem('seenCModeAlert')) {
            localStorage.setItem('seenCModeAlert', 'true');
            htmlAlert(
                shellText("Controller mode enabled"),
                shellText("Controller mode is now enabled! Use Deltamod with your controller. Your left stick can help you move your mouse."),
                [{ text: shellText("Ok") }],
                'stadia_controller'
            );
        }
    } else {
        document.querySelector('.glyph').style.display = 'none';
        if ((await window.deltamodBackend.invoke('getOS', [])).platform != 'linux') {
            window.addEventListener("gamepadconnected", async (event) => {
                if (await window.deltamodBackend.invoke('getUniqueFlag', ["CONTROLLER"]) === false) {
                    return;
                }
                if (!event.gamepad.id.toLowerCase().includes('dualshock') && !event.gamepad.id.toLowerCase().includes('dualsense')) {
                    return;
                }
                var res = await htmlAlert(
                    shellText("Controller mode"),
                    shellText("It looks like you have a controller connected. Do you want to enable controller mode? Controller mode allows you to use Deltamod with your controller. Your left stick can help you move your mouse."),
                    [
                        { text: shellText("Yes"), resolveWith: true },
                        { text: shellText("No"), resolveWith: false }
                    ]
                );

                if (res) {
                    await window.deltamodBackend.invoke('cmode-on', []);
                }
            });
        }
    }

    if (await offerOfficialProfileImport()) {
        bootProgress(0.7, shellText("Waiting for profile import"));
        finishBoot();
        return;
    }

    var loaded = await window.deltamodBackend.invoke('loadedDeltarune',[]);
    bootProgress(0.56, shellText("Finding installed games"));

    if (await window.deltamodBackend.invoke('fetchSharedVariable',["gb1click"]) === true) {
        await page('goc-dl');
        finishBoot();
        return;
    }

    await new Promise(resolve => {
        var int = setInterval(async () => {
            if (renderedUser) {
                clearInterval(int);
                resolve();
            }
        }, 50);
    });
    bootProgress(0.72, shellText("Reading mod sources"));

    // Main App Branching Route
    if (loaded.loaded) {
        var available = await window.deltamodBackend.invoke('fireUpdate', []);
        console.log('Update check complete. Update available:', available);
        bootProgress(0.84, shellText("Checking patch tools"));

        var im = await invokeOptional('shouldGoIM', [], false);
        bootProgress(0.9, shellText("Preparing file overlay"));
        if (im) {
            await page('installmanager');
        } else {
            await page('main');
        }
        finishBoot();
        (window.requestIdleCallback || (callback => setTimeout(callback, 0)))(warmPageMarkupCache);

        invokeOptional('executeArgumentCmd', [], null);
    } else {
        await page('locate');
        finishBoot();
        (window.requestIdleCallback || (callback => setTimeout(callback, 0)))(warmPageMarkupCache);
        document.querySelectorAll('.sidebar-button').forEach(button => button.setAttribute('data-disabled', 'true'));
        invokeOptional('executeArgumentCmd', [], null);
    }
})().catch(error => {
    console.error('Deltamod initialization failed:', error);
    window.DeltamodBoot?.fail(shellText("Continuing"));
});

function closeAudio() {
    if (audio) {
        audio.pause();
    }
    const themeVideo = getThemeBackgroundVideo();
    if (themeVideo) {
        themeVideo.pause();
    }
}

function openAudio() {
    if (audio && audio.src) {
        audio.play().catch(error => {
            // Silently fail if audio play is blocked
        });
    }
    const themeVideo = getThemeBackgroundVideo();
    if (themeVideo?.src) {
        themeVideo.play().catch(() => {});
    }
}

/**
 * ==========================================
 * Late Execution Modules (Shop Checker)
 * ==========================================
 */
(async () => {
    renderuser();

    if ((await window.deltamodBackend.invoke('validateGamebananaToken'))) {
        document.getElementById('collectionsRibbon').style.display = 'inline-flex';
    }
})();
