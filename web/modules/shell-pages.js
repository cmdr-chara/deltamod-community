window._onClosePage = window._onClosePage || [];

const PAGE_STYLESHEET_OVERRIDES = Object.freeze({
    allmods: './views/main/main.css'
});

const PAGE_REGISTRY = Object.freeze(Object.fromEntries([
    'allmods',
    'allmods-v2',
    'collection-exportchoose',
    'collections',
    'credits',
    'gamebanana-browse',
    'gamebanana-leave-comment',
    'goc-dl',
    'installmanager',
    'locate',
    'main',
    'options',
    'patching',
    'themesel'
].map(name => [name, Object.freeze({
    name,
    html: `./views/${name}/index.html`,
    script: `./views/${name}/index.js`,
    base: `./views/${name}/`,
    stylesheet: PAGE_STYLESHEET_OVERRIDES[name] || null
})])));

const pageMarkupCache = new Map();

function loadPageMarkup(pageDefinition) {
    if (!pageMarkupCache.has(pageDefinition.html)) {
        const request = fetch(pageDefinition.html)
            .then(response => {
                if (!response.ok) {
                    throw new Error(`Failed to load page ${pageDefinition.name}: HTTP ${response.status}`);
                }
                return response.text();
            })
            .catch(error => {
                pageMarkupCache.delete(pageDefinition.html);
                throw error;
            });
        pageMarkupCache.set(pageDefinition.html, request);
    }
    return pageMarkupCache.get(pageDefinition.html);
}

function warmPageMarkupCache() {
    for (const pageDefinition of Object.values(PAGE_REGISTRY)) {
        loadPageMarkup(pageDefinition).catch(error => {
            console.warn(`Unable to prepare page ${pageDefinition.name}:`, error);
        });
    }
}

function loadPageScript(pageDefinition) {
    if (currentPageScript) {
        currentPageScript.remove();
        currentPageScript = null;
    }

    return new Promise((resolve, reject) => {
        const script = document.createElement('script');
        script.src = pageDefinition.script;
        script.async = false;
        script.dataset.pageScript = pageDefinition.name;
        script.addEventListener('load', () => resolve(), { once: true });
        script.addEventListener(
            'error',
            () => reject(new Error(`Failed to load script for page: ${pageDefinition.name}`)),
            { once: true }
        );
        currentPageScript = script;
        document.body.appendChild(script);
    });
}

/**
 * Wrapper for invoking the native backend.
 */
async function invoke(...params) {
    return window.deltamodBackend.invoke(...params);
}

/**
 * Generates and appends glyph icons to the DOM.
 * @param {Array} jsonArr - Array of glyph objects { icon, description }
 */
