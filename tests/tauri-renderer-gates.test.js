const fs = require('node:fs');
const path = require('node:path');
const { readShellSource } = require('./shell-source');

const root = path.join(__dirname, '..');
const read = relativePath => relativePath === 'web/index.js'
    ? readShellSource(root)
    : fs.readFileSync(path.join(root, relativePath), 'utf8');

describe('Tauri renderer capability gates', () => {
    it('disables beta-facing unsupported installation, account, tool, and download controls', () => {
        const options = read('web/views/options/index.js');
        const installations = read('web/views/installmanager/index.js');
        const shop = read('web/views/gamebanana-browse/index.js');
        const collections = read('web/views/collections/index.js');

        for (const channel of [
            'removeSteamIntegration', 'installDeltamodCLI',
            'openFlagDatabase', 'cmode-on', 'loginGamebanana'
        ]) {
            expect(options).toContain(`isCommandAvailable('${channel}')`);
        }
        expect(installations).toContain("isCommandAvailable('createInstallLink')");
        expect(shop).toContain("isCommandAvailable('modSources:downloadNexus')");
        expect(collections).toContain("isCommandAvailable('gamebanana_downloadAllInCollection')");
    });

    it('uses optional invocation for unsupported startup and event-driven commands', () => {
        const app = read('web/index.js');
        const options = read('web/views/options/index.js');
        const patching = read('web/views/patching/index.js');

        for (const channel of [
            'shouldGoIM', 'executeArgumentCmd',
            'getGamebananaUserinfo'
        ]) {
            expect(app).toMatch(new RegExp(`invokeOptional\\(\\s*['\"]${channel}`));
        }
        // The implemented update path must propagate failures to its notice,
        // not silently absorb them as an optional legacy command.
        expect(app).toContain("invoke('start-update', []);");
        expect(app).toContain("invoke('ignore-update', []);");
        expect(app).toContain('deltamodUpdateNotice?.failure');
        for (const channel of ['isCMode', 'cmode-on', 'cmode-off']) {
            expect(app).toContain(`.invoke('${channel}'`);
        }
        expect(fs.existsSync(path.join(root, 'web/views/deleteall'))).toBe(false);
        expect(app).not.toContain("'deleteall'");
        expect(options).not.toContain('rebootDev');
        expect(options).not.toContain("page('deleteall')");
        expect(patching).not.toContain('npsCallback');
        expect(patching).toContain("await page('main')");
        expect(patching).not.toContain('nextButton.disabled = true');
    });

    it('keeps cache and recovery deletion separate and danger-confirmed', () => {
        const options = read('web/views/options/index.js');

        expect(options).toContain("invoke('storage:clearCache', [])");
        expect(options).toContain("isCommandAvailable('storage:deleteRecoveryData')");
        expect(options).toContain("invoke('storage:deleteRecoveryData', [])");
        expect(options).toContain("if (choice !== 'delete') return");
        expect(options).toContain('Active and required recovery data will be preserved.');
    });
});
