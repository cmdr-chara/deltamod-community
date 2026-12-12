// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const os = require('os');
const path = require('path');
const { EventEmitter } = require('events');
const { afterEach, describe, expect, it } = globalThis;
const {
    assertCsxPlatformSupported,
    buildPatchPlan,
    validatePatchPlanFallback,
    restore,
    startGamePatch,
    terminateProcessTree
} = require('../node/GamePatching');

const roots = [];

function fixture() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-patch-test-'));
    roots.push(root);
    const game = path.join(root, 'game');
    const mods = path.join(root, 'mods');
    const mod = path.join(mods, 'Mod_example');
    fs.mkdirSync(path.join(game, 'data'), { recursive: true });
    fs.mkdirSync(path.join(mod, 'files'), { recursive: true });
    fs.writeFileSync(path.join(game, 'data', 'target.txt'), 'original');
    fs.writeFileSync(path.join(mod, 'files', 'replacement.txt'), 'replacement');
    fs.writeFileSync(path.join(mod, 'meta.toml'), '[metadata]\nname="Example"');
    fs.writeFileSync(path.join(mod, '__deltaID.json'), '{"uniqueId":"example-id"}');
    return { root, game, mods, mod };
}

afterEach(() => {
    while (roots.length) fs.rmSync(roots.pop(), { recursive: true, force: true });
});

describe('patch planning', () => {
    it('preflights CSX platform support', () => {
        expect(() => assertCsxPlatformSupported({ scripts: [{}] }, 'win32', 'x64')).not.toThrow();
        expect(() => assertCsxPlatformSupported({ scripts: [{}] }, 'linux', 'x64')).not.toThrow();
        expect(() => assertCsxPlatformSupported({ scripts: [{}] }, 'darwin', 'x64')).not.toThrow();
        expect(() => assertCsxPlatformSupported({ scripts: [{}] }, 'darwin', 'arm64')).toThrow(/not packaged/i);
        expect(() => assertCsxPlatformSupported({ scripts: [] }, 'darwin', 'arm64')).not.toThrow();
    });

    it('falls back to force-killing an owned child when no process group is available', () => {
        const child = { exitCode: null, kill: vi.fn() };
        terminateProcessTree(child, 'linux');
        expect(child.kill).toHaveBeenCalledWith('SIGKILL');
    });

    it('builds a contained direct patch plan', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const plan = buildPatchPlan(data.game, data.mods, ['example-id']);
        expect(plan.operationCount).toBe(1);
        expect(plan.direct[0].target).toBe(path.join(data.game, 'data', 'target.txt'));
    });

    it('rejects linked game and mod roots instead of resolving through them', () => {
        const data = fixture();
        const realGame = `${data.game}-real`;
        fs.renameSync(data.game, realGame);
        fs.symlinkSync(realGame, data.game, 'dir');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id']))
            .toThrow(/game directory is unavailable/i);

        fs.rmSync(data.game);
        fs.renameSync(realGame, data.game);
        const realMods = `${data.mods}-real`;
        fs.renameSync(data.mods, realMods);
        fs.symlinkSync(realMods, data.mods, 'dir');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id']))
            .toThrow(/mod store is unavailable/i);
    });

    it('rejects linked patch source and target components in fallback planning', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const source = path.join(data.mod, 'files', 'replacement.txt');
        const linkedSource = path.join(data.mod, 'files', 'linked-source.txt');
        fs.symlinkSync(source, linkedSource);
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/linked-source.txt" to="data/target.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/link|reparse/i);

        fs.rmSync(linkedSource, { force: true });
        const realTarget = path.join(data.game, 'real-target.txt');
        const linkedTarget = path.join(data.game, 'linked-target.txt');
        fs.writeFileSync(realTarget, 'original');
        fs.symlinkSync(realTarget, linkedTarget);
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="linked-target.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/link|reparse/i);
    });

    it('rejects a linked intermediate target directory in fallback planning', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const real = path.join(data.game, 'real');
        fs.mkdirSync(real);
        fs.symlinkSync(real, path.join(data.game, 'linked'), 'dir');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="linked/new-file.txt"/></root>');

        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/link|reparse/i);
    });

    it('rejects a target that escapes the game', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="../outside.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/traversal|escapes/i);
    });

    it('rejects a source that escapes the mod', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="../outside.txt" to="data/target.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/traversal|escapes/i);
    });

    it('rejects missing, ambiguous, and invalid selected mod identities', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root/>');
        expect(() => buildPatchPlan(data.game, data.mods, ['missing-id'])).toThrow(/selected mod data is unavailable/i);

        const duplicate = path.join(data.mods, 'Mod_duplicate');
        fs.mkdirSync(duplicate, { recursive: true });
        fs.writeFileSync(path.join(duplicate, '__deltaID.json'), '{"uniqueId":"example-id"}');
        fs.writeFileSync(path.join(duplicate, 'modding.xml'), '<root/>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/selected mod data is unavailable/i);
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id\n'])).toThrow(/selected mod id is invalid/i);
    });

    it('preserves requested mod order when loading patch manifests', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="first.txt"/></root>');
        const second = path.join(data.mods, 'Mod_second');
        fs.mkdirSync(path.join(second, 'files'), { recursive: true });
        fs.writeFileSync(path.join(second, 'files', 'replacement.txt'), 'second');
        fs.writeFileSync(path.join(second, 'meta.toml'), '[metadata]\nname="Second"');
        fs.writeFileSync(path.join(second, '__deltaID.json'), '{"uniqueId":"second-id"}');
        fs.writeFileSync(path.join(second, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="second.txt"/></root>');

        const plan = buildPatchPlan(data.game, data.mods, ['second-id', 'example-id']);
        expect(plan.mods.map(mod => mod.uuid)).toEqual(['second-id', 'example-id']);
        expect(plan.direct.map(patch => patch.to)).toEqual(['second.txt', 'first.txt']);
    });

    it('rejects oversized, linked, and node-flooded patch manifests', () => {
        let data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), `<root>${' '.repeat(1024 * 1024)}</root>`);
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/invalid modding\.xml/i);

        data = fixture();
        fs.symlinkSync(path.join(data.root, 'foreign.xml'), path.join(data.mod, 'modding.xml'));
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/invalid modding\.xml|missing its patch manifest/i);

        data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), `<root>${'<node/>'.repeat(50_000)}</root>`);
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/node limit/i);
    });

    it('validates variant markers with native whitespace and path rules', () => {
        let data = fixture();
        fs.writeFileSync(path.join(data.mod, 'variant.xml'), '<root/>');
        fs.writeFileSync(path.join(data.mod, '__variant'), 'variant.xml\n');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).not.toThrow();

        data = fixture();
        fs.writeFileSync(path.join(data.mod, '__variant'), ' variant.xml');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/invalid modding\.xml/i);
    });

    it('rejects a patch source mutated while it is being hashed', () => {
        const data = fixture();
        const source = path.join(data.mod, 'files', 'replacement.txt');
        fs.writeFileSync(source, Buffer.alloc(2 * 1024 * 1024, 'a'));
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const originalRead = fs.readSync;
        let mutated = false;
        fs.readSync = function readSyncWithMutation(fd, buffer, offset, length, position) {
            const result = originalRead.call(fs, fd, buffer, offset, length, position);
            if (!mutated && buffer.length === 1024 * 1024 && result > 0) {
                fs.writeFileSync(source, Buffer.alloc(2 * 1024 * 1024, 'b'));
                mutated = true;
            }
            return result;
        };
        try {
            expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/changed while it was being hashed/i);
        } finally {
            fs.readSync = originalRead;
        }
    });

    it('fallback approval rejects a source mutated during validation', () => {
        const data = fixture();
        const source = path.join(data.mod, 'files', 'replacement.txt');
        fs.writeFileSync(path.join(data.game, 'data', 'second.txt'), 'second-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'second.txt'), 'second-replacement');
        fs.writeFileSync(
            path.join(data.mod, 'modding.xml'),
            '<root><patch type="override" patch="files/replacement.txt" to="data/target.txt"/><patch type="override" patch="files/second.txt" to="data/second.txt"/></root>'
        );
        let mapped = 0;
        const plan = buildPatchPlan(data.game, data.mods, ['example-id'], {
            mapPatchTarget: value => {
                mapped += 1;
                if (mapped === 2) fs.writeFileSync(source, 'mutated during validation');
                return value;
            }
        });

        expect(() => validatePatchPlanFallback(plan)).toThrow(/changed during validation/i);
    });

    it('applies a platform target mapping before containment checks', () => {
        const data = fixture();
        fs.mkdirSync(path.join(data.game, 'assets'), { recursive: true });
        fs.writeFileSync(path.join(data.game, 'assets', 'game.unx'), 'original');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data.win"/></root>');
        const plan = buildPatchPlan(data.game, data.mods, ['example-id'], {
            mapPatchTarget: target => target === 'data.win' ? 'assets/game.unx' : target
        });
        expect(plan.direct[0].target).toBe(path.join(data.game, 'assets', 'game.unx'));
    });

    it('preserves patch type order and groups merge operations', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.game, 'data', 'second.txt'), 'original');
        fs.writeFileSync(path.join(data.mod, 'files', 'second.bin'), 'patch');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), [
            '<root>',
            '<patch type="override" patch="files/replacement.txt" to="new.txt"/>',
            '<patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/>',
            '<patch type="g3mpatch" patch="files/second.bin" to="data/target.txt"/>',
            '<patch type="copy" patch="files/second.bin" to="second-new.txt"/>',
            '</root>'
        ].join(''));
        const plan = buildPatchPlan(data.game, data.mods, ['example-id']);
        expect(plan.direct.map(patch => patch.type)).toEqual(['override', 'copy']);
        expect(plan.merged).toHaveLength(1);
        expect(plan.merged[0].patches.map(patch => patch.type)).toEqual(['xdelta', 'g3mpatch']);
        expect(plan.operationCount).toBe(3);
    });

    it('rejects patch sources over native artifact and total size limits', () => {
        let data = fixture();
        const oversized = path.join(data.mod, 'files', 'replacement.txt');
        fs.truncateSync(oversized, 8 * 1024 * 1024 * 1024 + 1);
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="new.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/artifact size limits/i);

    });

    it('rejects conflicts between direct, merge, and CSX patch groups', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.game, 'data.win'), 'game');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data/target.txt"/><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/direct and merge/i);
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/><patch type="override" patch="files/replacement.txt" to="data.win"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/CSX|non-direct/i);
    });

    it('plans CSX scripts for a GameMaker data file', () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        const script = path.join(data.mod, 'files', 'patch.csx');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(script, 'Data.GeneralInfo.Name.Content = "Patched";');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');

        const plan = buildPatchPlan(data.game, data.mods, ['example-id']);

        expect(plan.scripts).toHaveLength(1);
        expect(plan.scripts[0].patches[0].source).toBe(script);
        expect(plan.scripts[0].target).toBe(gameData);
    });

    it('rejects hard-linked or excessively deep CSX resources before execution', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.linkSync(path.join(data.mod, 'files', 'patch.csx'), path.join(data.mod, 'files', 'linked.csx'));
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/hardlink/i);

        fs.rmSync(path.join(data.mod, 'files', 'linked.csx'));
        let nested = path.join(data.mod, 'files');
        for (let index = 0; index < 34; index += 1) {
            nested = path.join(nested, `d${index}`);
            fs.mkdirSync(nested);
        }
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/nesting limit/i);
    });

    it('rejects CSX resource trees over the total size limit before copying', () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        for (const name of ['one.bin', 'two.bin']) {
            const file = path.join(data.mod, 'files', name);
            fs.closeSync(fs.openSync(file, 'w'));
            fs.truncateSync(file, 20 * 1024 * 1024 * 1024);
        }
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');

        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/total size limit/i);
    });

    it('rejects CSX scripts targeting a non-GameMaker file', () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'return;');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data/target.txt"/></root>');
        expect(() => buildPatchPlan(data.game, data.mods, ['example-id'])).toThrow(/GameMaker data file/i);
    });

    it('stages successful CSX output and keeps it recoverable', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'files', 'resource.txt'), 'companion');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        let invocation;
        const spawnImpl = (command, args, options) => {
            invocation = { command, args, options };
            invocation.scriptContent = fs.readFileSync(args.at(-1), 'utf8');
            invocation.companionContent = fs.readFileSync(path.join(path.dirname(args.at(-1)), 'resource.txt'), 'utf8');
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                const input = args[1];
                const output = args[args.indexOf('--output') + 1];
                fs.writeFileSync(output, `${fs.readFileSync(input, 'utf8')}-patched`);
                child.emit('close', 0);
            });
            return child;
        };

        const originalCopyFile = fs.copyFileSync;
        fs.copyFileSync = vi.fn((source, destination, mode) => {
            if (source === gameData || String(source).startsWith(`${data.mod}${path.sep}`)) {
                throw new Error('CSX staging must not copy through paths');
            }
            return originalCopyFile.call(fs, source, destination, mode);
        });
        let result;
        try {
            result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
                platform: 'win32',
                arch: 'x64',
                undertaleModCliPath: process.execPath,
                spawnImpl
            });
        } finally {
            fs.copyFileSync = originalCopyFile;
        }

        expect(result.patched).toBe(true);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original-patched');
        expect(invocation.command).toBe(process.execPath);
        expect(invocation.args.slice(0, 2)).toEqual(['load', expect.any(String)]);
        expect(invocation.args).toContain('--scripts');
        expect(invocation.args.at(-1)).toMatch(/[\\/]files[\\/]patch\.csx$/);
        expect(invocation.scriptContent).toBe('script');
        expect(invocation.companionContent).toBe('companion');
        expect(invocation.options.shell).toBe(false);
        expect(invocation.options.cwd).toBe(path.dirname(process.execPath));
        expect(invocation.options.env).not.toHaveProperty('NEXUS_API_KEY');
        restore(data.game);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
    });

    it('rejects a linked G3MTool executable before spawning it', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const linkedTool = path.join(data.root, 'linked-g3mtool');
        fs.symlinkSync(process.execPath, linkedTool);
        const spawnImpl = vi.fn();

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            patcherPath: linkedTool,
            spawnImpl
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/G3MTool executable is not a regular file/i);
        expect(spawnImpl).not.toHaveBeenCalled();
    });

    it('rejects a non-pinned G3MTool executable before spawning it', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const spawnImpl = vi.fn();

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            patcherPath: process.execPath,
            spawnImpl,
            verifyToolIntegrity: true
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/pinned release checksum/i);
        expect(spawnImpl).not.toHaveBeenCalled();
    });

    it('rejects a non-pinned UndertaleModCli executable before spawning it', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.game, 'data.win'), 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        const spawnImpl = vi.fn();

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            undertaleModCliPath: process.execPath,
            spawnImpl,
            verifyToolIntegrity: true
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/pinned release checksum/i);
        expect(spawnImpl).not.toHaveBeenCalled();
    });

    it('runs G3MTool with a scrubbed environment', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        let invocation;
        const spawnImpl = (command, args, options) => {
            invocation = { command, args, options };
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                fs.writeFileSync(args.at(-1), 'patched');
                child.emit('close', 0);
            });
            return child;
        };
        process.env.NEXUS_API_KEY = 'test-secret';
        process.env.PATCH_TEST_BENIGN_VARIABLE = 'not-needed-by-the-tool';
        try {
            const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
                patcherPath: process.execPath,
                spawnImpl
            });
            expect(result.patched).toBe(true);
        } finally {
            delete process.env.NEXUS_API_KEY;
            delete process.env.PATCH_TEST_BENIGN_VARIABLE;
        }

        expect(invocation.command).toBe(process.execPath);
        expect(invocation.args.slice(0, 2)).toEqual(['patch', 'apply']);
        for (const fileArgument of invocation.args.slice(2)) {
            expect(path.isAbsolute(fileArgument)).toBe(true);
            expect(fileArgument).toContain('deltamod-csx-');
        }
        expect(invocation.args[2]).not.toBe(path.join(data.game, 'data', 'target.txt'));
        expect(invocation.args[3]).not.toBe(path.join(data.mod, 'files', 'replacement.txt'));
        expect(invocation.args.at(-1)).not.toBe(path.join(data.game, 'data', 'target.txt'));
        expect(invocation.options.cwd).toContain('deltamod-csx-');
        expect(invocation.options.env).not.toHaveProperty('NEXUS_API_KEY');
        expect(invocation.options.env).not.toHaveProperty('PATCH_TEST_BENIGN_VARIABLE');
        expect(invocation.options.env.PATH).toBe(process.env.PATH);
        expect(invocation.options.shell).toBe(false);
    });

    it('runs G3MTool from a private executable copy', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        let invocation;
        let stagedExistsDuringSpawn = false;
        const spawnImpl = (command, args) => {
            stagedExistsDuringSpawn = fs.existsSync(command);
            invocation = { command, args };
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                fs.writeFileSync(args.at(-1), 'patched');
                child.emit('close', 0);
            });
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            patcherPath: process.execPath,
            spawnImpl,
            stageToolExecutable: true
        });

        expect(result.patched).toBe(true);
        expect(invocation.command).not.toBe(process.execPath);
        expect(invocation.command).toContain('deltamod-csx-');
        expect(stagedExistsDuringSpawn).toBe(true);
        expect(fs.existsSync(invocation.command)).toBe(false);
    });

    it('uses a Windows reference base for renamed xdelta targets', async () => {
        const data = fixture();
        fs.mkdirSync(path.join(data.game, 'assets'), { recursive: true });
        const target = path.join(data.game, 'assets', 'game.unx');
        fs.writeFileSync(target, 'native-original');
        const referenceRoot = path.join(data.root, 'reference');
        fs.mkdirSync(referenceRoot, { recursive: true });
        fs.writeFileSync(path.join(referenceRoot, 'data.win'), 'windows-reference');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data.win"/></root>');
        const spawnImpl = (command, args) => {
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                fs.copyFileSync(args[2], args.at(-1));
                child.emit('close', 0);
            });
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            mapPatchTarget: value => value === 'data.win' ? 'assets/game.unx' : value,
            referenceRoot,
            patcherPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(true);
        expect(fs.readFileSync(target, 'utf8')).toBe('windows-reference');
    });

    it('fails renamed xdelta targets when no Windows reference exists', async () => {
        const data = fixture();
        fs.mkdirSync(path.join(data.game, 'assets'), { recursive: true });
        const target = path.join(data.game, 'assets', 'game.unx');
        fs.writeFileSync(target, 'native-original');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data.win"/></root>');
        const spawnImpl = vi.fn();

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            mapPatchTarget: value => value === 'data.win' ? 'assets/game.unx' : value,
            patcherPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/windows reference.*unavailable/i);
        expect(spawnImpl).not.toHaveBeenCalled();
        expect(fs.readFileSync(target, 'utf8')).toBe('native-original');
    });

    it('requires a Windows reference when any grouped merge patch is xdelta', async () => {
        const data = fixture();
        fs.mkdirSync(path.join(data.game, 'assets'), { recursive: true });
        const target = path.join(data.game, 'assets', 'game.unx');
        fs.writeFileSync(target, 'native-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'binary.xdelta'), 'binary patch');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), [
            '<root>',
            '<patch type="g3mpatch" patch="files/replacement.txt" to="data.win"/>',
            '<patch type="xdelta" patch="files/binary.xdelta" to="data.win"/>',
            '</root>'
        ].join(''));
        const spawnImpl = vi.fn();

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            mapPatchTarget: value => value === 'data.win' ? 'assets/game.unx' : value,
            patcherPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/windows reference.*unavailable/i);
        expect(spawnImpl).not.toHaveBeenCalled();
        expect(fs.readFileSync(target, 'utf8')).toBe('native-original');
    });

    it('uses the native data file as an explicit g3mpatch fallback base', async () => {
        const data = fixture();
        fs.mkdirSync(path.join(data.game, 'assets'), { recursive: true });
        const target = path.join(data.game, 'assets', 'game.unx');
        fs.writeFileSync(target, 'native-original');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="g3mpatch" patch="files/replacement.txt" to="data.win"/></root>');
        const spawnImpl = (command, args) => {
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                fs.writeFileSync(args.at(-1), `${fs.readFileSync(args[2], 'utf8')}-patched`);
                child.emit('close', 0);
            });
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            mapPatchTarget: value => value === 'data.win' ? 'assets/game.unx' : value,
            patcherPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(true);
        expect(fs.readFileSync(target, 'utf8')).toBe('native-original-patched');
    });

    it('terminates G3MTool when aggregate diagnostics overflow', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        let child;
        const terminateProcessTree = vi.fn();
        const spawnImpl = () => {
            child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => child.stderr.emit('data', Buffer.alloc(129, 'x')));
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            patcherPath: process.execPath,
            spawnImpl,
            terminateProcessTree,
            maxOutputBytes: 128
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/exceeded the aggregate stdout\/stderr limit of 128 bytes/i);
        expect(terminateProcessTree).toHaveBeenCalledWith(child);
    });

    it('bounds aggregate patch diagnostics in the returned full log', async () => {
        const data = fixture();
        const xml = ['<root>'];
        for (let index = 0; index < 5; index += 1) {
            const targetName = `data-${index}.win`;
            fs.writeFileSync(path.join(data.game, targetName), `original-${index}`);
            xml.push(`<patch type="xdelta" patch="files/replacement.txt" to="${targetName}"/>`);
        }
        xml.push('</root>');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), xml.join(''));
        const spawnImpl = (command, args) => {
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                fs.writeFileSync(args.at(-1), 'patched');
                child.stdout.emit('data', Buffer.alloc(1024 * 1024, 'x'));
                child.emit('close', 0);
            });
            return child;
        };
        const originalWrite = process.stdout.write;
        process.stdout.write = () => true;

        let result;
        try {
            result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
                patcherPath: process.execPath,
                spawnImpl
            });
        } finally {
            process.stdout.write = originalWrite;
        }

        expect(result.patched).toBe(true);
        expect(Buffer.byteLength(result.fullLog)).toBeLessThanOrEqual(4 * 1024 * 1024);
        expect(result.fullLog).toContain('[Patch diagnostics truncated]');
    });

    it('leaves the game unchanged when a CSX script fails', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'throw new Exception();');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        const spawnImpl = () => {
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => child.emit('close', 1));
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(false);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
        expect(fs.existsSync(path.join(data.game, '.deltamod-community-patch-journal.json'))).toBe(false);
    });

    it('rejects a direct patch source changed without changing metadata', async () => {
        const data = fixture();
        const source = path.join(data.mod, 'files', 'replacement.txt');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="new.txt"/></root>');
        const approvedPlan = buildPatchPlan(data.game, data.mods, ['example-id']);
        const stat = fs.lstatSync(source, { bigint: true });
        fs.writeFileSync(source, 'REPLACEMENT');
        fs.utimesSync(source, Number(stat.atimeNs) / 1e9, Number(stat.mtimeNs) / 1e9);

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            approvedPlan,
            validatePatchPlanNative: async request => ({ operationCount: 1, patchCount: request.patches.length })
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/changed after it was approved/i);
        expect(fs.existsSync(path.join(data.game, 'new.txt'))).toBe(false);
    });

    it('rejects a CSX script changed after approval', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        const script = path.join(data.mod, 'files', 'patch.csx');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(script, 'approved script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        const approvedPlan = buildPatchPlan(data.game, data.mods, ['example-id']);
        fs.writeFileSync(script, 'swapped script');

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            approvedPlan,
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl: () => { throw new Error('The changed script must not execute.'); }
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/changed (?:after (?:it|they) were approved|during validation)/i);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
    });

    it('rejects companion resources changed after approval', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        const resource = path.join(data.mod, 'files', 'resource.txt');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(resource, 'approved resource');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        const approvedPlan = buildPatchPlan(data.game, data.mods, ['example-id']);
        fs.writeFileSync(resource, 'swapped resource');

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            approvedPlan,
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl: () => { throw new Error('Changed resources must not execute.'); }
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/resources.*changed after they were approved/i);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
    });

    it('rejects CSX before execution on unsupported platforms', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'darwin',
            arch: 'arm64',
            spawnImpl: () => { throw new Error('Unsupported platforms must not execute.'); }
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/not packaged for darwin-arm64/i);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
    });

    it('terminates UndertaleModCli when aggregate diagnostics overflow', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        let child;
        const terminateProcessTree = vi.fn();
        const spawnImpl = () => {
            child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => child.stderr.emit('data', Buffer.alloc(129, 'x')));
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl,
            terminateProcessTree,
            maxOutputBytes: 128
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/exceeded the aggregate stdout\/stderr limit of 128 bytes/i);
        expect(terminateProcessTree).toHaveBeenCalledWith(child);
    });

    it('does not copy through a target link created after backup', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const target = path.join(data.game, 'data', 'target.txt');
        const outside = path.join(data.root, 'outside.txt');
        fs.writeFileSync(outside, 'outside');
        const originalOpen = fs.openSync;
        const originalRm = fs.rmSync;
        const removedTargets = [];
        fs.openSync = function openSyncWithRace(filePath, flags, mode) {
            if (filePath === target && flags === 'wx' && !fs.existsSync(target)) {
                fs.symlinkSync(outside, target);
            }
            return originalOpen.call(fs, filePath, flags, mode);
        };
        fs.rmSync = function rmSyncObservingTarget(filePath, options) {
            if (filePath === target) removedTargets.push(filePath);
            return originalRm.call(fs, filePath, options);
        };
        try {
            const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {});
            expect(result.patched).toBe(false);
            expect(result.log).toMatch(/EEXIST|already exists/i);
        } finally {
            fs.openSync = originalOpen;
            fs.rmSync = originalRm;
        }
        expect(removedTargets).toEqual([target]);
        expect(fs.readFileSync(outside, 'utf8')).toBe('outside');
        expect(fs.readFileSync(target, 'utf8')).toBe('original');
    });

    it('does not delete a regular target recreated after backup when exclusive creation fails', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const target = path.join(data.game, 'data', 'target.txt');
        const originalOpen = fs.openSync;
        const originalRm = fs.rmSync;
        const removedTargets = [];
        fs.openSync = function openSyncWithRace(filePath, flags, mode) {
            if (filePath === target && flags === 'wx' && !fs.existsSync(target)) {
                fs.writeFileSync(target, 'recreated');
            }
            return originalOpen.call(fs, filePath, flags, mode);
        };
        fs.rmSync = function rmSyncObservingTarget(filePath, options) {
            if (filePath === target) removedTargets.push(filePath);
            return originalRm.call(fs, filePath, options);
        };
        try {
            const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {});
            expect(result.patched).toBe(false);
            expect(result.log).toMatch(/EEXIST|already exists/i);
        } finally {
            fs.openSync = originalOpen;
            fs.rmSync = originalRm;
        }
        expect(removedTargets).toEqual([]);
        expect(fs.readFileSync(target, 'utf8')).toBe('original');
    });

    it('creates missing nested target parents for new direct patches', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="data/nested/created.txt"/></root>');

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {});

        expect(result.patched).toBe(true);
        expect(fs.readFileSync(path.join(data.game, 'data', 'nested', 'created.txt'), 'utf8')).toBe('replacement');
        restore(data.game);
        expect(fs.existsSync(path.join(data.game, 'data', 'nested', 'created.txt'))).toBe(false);
    });

    it('rejects oversized UndertaleModCli output and restores the target', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.game, 'game.unx'), 'FORM-second');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/><patch type="csx" patch="files/patch.csx" to="game.unx"/></root>');
        let spawnCount = 0;
        const spawnImpl = (command, args) => {
            spawnCount += 1;
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                const output = args[args.indexOf('--output') + 1];
                fs.writeFileSync(output, '');
                fs.truncateSync(output, 8 * 1024 * 1024 * 1024 + 1);
                child.emit('close', 0);
            });
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/artifact size limit|total size limit/i);
        expect(spawnCount).toBe(1);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
        expect(fs.readFileSync(path.join(data.game, 'game.unx'), 'utf8')).toBe('FORM-second');
    });

    it('waits for UndertaleModCli output streams before reporting failure', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.game, 'data.win'), 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        const spawnImpl = () => {
            const child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => {
                child.emit('exit', 1);
                child.stderr.emit('data', 'late diagnostic');
                child.emit('close', 1);
            });
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl
        });

        expect(result.patched).toBe(false);
        expect(result.log).toContain('late diagnostic');
    });

    it('cancels UndertaleModCli and leaves the game unchanged', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'script');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        const controller = new AbortController();
        let child;
        const terminateProcessTree = vi.fn();
        const spawnImpl = () => {
            child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => controller.abort());
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl,
            terminateProcessTree,
            signal: controller.signal
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/undertalemodcli was cancelled/i);
        expect(terminateProcessTree).toHaveBeenCalledWith(child);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
    });

    it('cancels G3MTool and rolls back the target', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="xdelta" patch="files/replacement.txt" to="data/target.txt"/></root>');
        const controller = new AbortController();
        let child;
        const terminateProcessTree = vi.fn();
        const spawnImpl = () => {
            child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            queueMicrotask(() => controller.abort());
            return child;
        };
        const target = path.join(data.game, 'data', 'target.txt');

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            patcherPath: process.execPath,
            spawnImpl,
            terminateProcessTree,
            signal: controller.signal
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/g3mtool was cancelled/i);
        expect(terminateProcessTree).toHaveBeenCalledWith(child);
        expect(fs.readFileSync(target, 'utf8')).toBe('original');
        expect(fs.existsSync(path.join(data.game, '.deltamod-community-patch-journal.json'))).toBe(false);
    });

    it('leaves the game unchanged when UndertaleModCli times out', async () => {
        const data = fixture();
        const gameData = path.join(data.game, 'data.win');
        fs.writeFileSync(gameData, 'FORM-original');
        fs.writeFileSync(path.join(data.mod, 'files', 'patch.csx'), 'while (true) {}');
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="csx" patch="files/patch.csx" to="data.win"/></root>');
        let child;
        const terminateProcessTree = vi.fn();
        const spawnImpl = () => {
            child = new EventEmitter();
            child.stdout = new EventEmitter();
            child.stderr = new EventEmitter();
            child.kill = vi.fn();
            return child;
        };

        const result = await startGamePatch(data.game, data.mods, ['example-id'], null, null, {
            platform: 'win32',
            arch: 'x64',
            undertaleModCliPath: process.execPath,
            spawnImpl,
            terminateProcessTree,
            timeoutMs: 5
        });

        expect(result.patched).toBe(false);
        expect(result.log).toMatch(/timed out/i);
        expect(terminateProcessTree).toHaveBeenCalledWith(child);
        expect(fs.readFileSync(gameData, 'utf8')).toBe('FORM-original');
    });

    it('recovers only files named by the transaction journal', () => {
        const data = fixture();
        const unrelatedBackup = path.join(data.game, 'unrelated.bak');
        const target = path.join(data.game, 'data', 'target.txt');
        const backupRoot = path.join(data.game, '.deltamod-community-patch-backups', '123-456');
        const backup = path.join(backupRoot, 'data', 'target.txt');
        fs.mkdirSync(path.dirname(backup), { recursive: true });
        fs.renameSync(target, backup);
        fs.writeFileSync(target, 'patched');
        fs.writeFileSync(unrelatedBackup, 'belongs to the game');
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({
                schemaVersion: 1,
                transactionId: '123-456',
                state: 'patched',
                operations: [{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]
            })
        );

        restore(data.game);

        expect(fs.readFileSync(target, 'utf8')).toBe('original');
        expect(fs.readFileSync(unrelatedBackup, 'utf8')).toBe('belongs to the game');
        expect(fs.existsSync(path.join(data.game, '.deltamod-community-patch-journal.json'))).toBe(false);
    });

    it('does not overwrite a preexisting journal temporary file', async () => {
        const data = fixture();
        fs.writeFileSync(path.join(data.mod, 'modding.xml'), '<root><patch type="override" patch="files/replacement.txt" to="new.txt"/></root>');
        const temporary = path.join(data.game, '.deltamod-community-patch-journal.json.tmp');
        fs.writeFileSync(temporary, 'do not replace');

        await expect(startGamePatch(data.game, data.mods, ['example-id'], null, null, {})).rejects.toThrow(/EEXIST|already exists/i);
        expect(fs.readFileSync(temporary, 'utf8')).toBe('do not replace');
        expect(fs.existsSync(path.join(data.game, 'new.txt'))).toBe(false);
    });

    it('rejects a linked primary journal instead of treating recovery as absent', () => {
        const data = fixture();
        fs.symlinkSync(path.join(data.root, 'missing-journal'), path.join(data.game, '.deltamod-community-patch-journal.json'));

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
    });

    it('rejects a hardlinked journal backup instead of promoting it', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const journalPath = path.join(data.game, '.deltamod-community-patch-journal.json');
        const shared = path.join(data.root, 'shared-journal');
        fs.writeFileSync(shared, JSON.stringify({
            schemaVersion: 1,
            transactionId: '123-456',
            state: 'patched',
            operations: []
        }));
        fs.linkSync(shared, `${journalPath}.bak`);

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.existsSync(journalPath)).toBe(false);
        expect(fs.lstatSync(`${journalPath}.bak`).nlink).toBe(2);
        expect(fs.existsSync(shared)).toBe(true);
    });

    it('recovers a durable journal backup when the primary journal is missing', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        const backupRoot = path.join(data.game, '.deltamod-community-patch-backups', '123-456');
        const backup = path.join(backupRoot, 'data', 'target.txt');
        fs.mkdirSync(path.dirname(backup), { recursive: true });
        fs.renameSync(target, backup);
        fs.writeFileSync(target, 'patched');
        const journalPath = path.join(data.game, '.deltamod-community-patch-journal.json');
        fs.writeFileSync(`${journalPath}.bak`, JSON.stringify({
            schemaVersion: 1,
            transactionId: '123-456',
            state: 'patched',
            operations: [{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]
        }));

        restore(data.game);

        expect(fs.readFileSync(target, 'utf8')).toBe('original');
        expect(fs.existsSync(journalPath)).toBe(false);
        expect(fs.existsSync(`${journalPath}.bak`)).toBe(false);
    });

    it('fails closed on a malformed recovered journal backup', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        const journalPath = path.join(data.game, '.deltamod-community-patch-journal.json');
        fs.writeFileSync(`${journalPath}.bak`, '{not json');

        expect(() => restore(data.game)).toThrow();
        expect(fs.readFileSync(target, 'utf8')).toBe('original');
    });

    it('refuses an invalid recovery journal without changing files', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({ schemaVersion: 1, transactionId: '../../escape', operations: [] })
        );

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.readFileSync(target, 'utf8')).toBe('original');
    });


    it('enforces the native journal schema and operation states', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        const journalPath = path.join(data.game, '.deltamod-community-patch-journal.json');
        const operation = { type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' };
        const valid = { schemaVersion: 1, transactionId: '123-456', state: 'patched', operations: [operation] };
        const invalidJournals = [
            { ...valid, unexpected: true },
            { ...valid, state: 'done' },
            { ...valid, operations: [{ ...operation, state: undefined }] },
            { ...valid, operations: [{ ...operation, unexpected: true }] },
            { ...valid, transactionId: '-' },
            { ...valid, transactionId: '1-' },
            { ...valid, transactionId: '-1' },
            { ...valid, transactionId: '1--1' },
            { ...valid, transactionId: `1${'0'.repeat(33_000)}-1` }
        ];

        for (const journal of invalidJournals) {
            fs.writeFileSync(journalPath, JSON.stringify(journal));
            expect(() => restore(data.game)).toThrow(/journal is invalid/i);
            expect(fs.readFileSync(target, 'utf8')).toBe('original');
        }
    });

    it('accepts legacy null backup fields on remove operations during recovery', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'created.txt');
        fs.writeFileSync(target, 'patched');
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({
                schemaVersion: 1,
                transactionId: '123-456',
                state: 'patched',
                operations: [{ type: 'remove', target: 'data/created.txt', backup: null, state: 'applied' }]
            })
        );

        restore(data.game);
        expect(fs.existsSync(target)).toBe(false);
        expect(fs.existsSync(path.join(data.game, '.deltamod-community-patch-journal.json'))).toBe(false);
    });

    it('rejects a symlinked target parent even when it stays inside the game', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const real = path.join(data.game, 'real');
        const linked = path.join(data.game, 'linked');
        fs.mkdirSync(real);
        fs.writeFileSync(path.join(real, 'target.txt'), 'original-linked');
        fs.symlinkSync(real, linked, 'dir');
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({
                schemaVersion: 1,
                transactionId: '123-456',
                state: 'patched',
                operations: [{ type: 'restore', target: 'linked/target.txt', backup: 'linked/target.txt', state: 'applied' }]
            })
        );

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.readFileSync(path.join(real, 'target.txt'), 'utf8')).toBe('original-linked');
    });

    it('refuses to replace a symlinked target during recovery', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        const backupRoot = path.join(data.game, '.deltamod-community-patch-backups', '123-456');
        const backup = path.join(backupRoot, 'data', 'target.txt');
        fs.mkdirSync(path.dirname(backup), { recursive: true });
        fs.writeFileSync(backup, 'original-backup');
        fs.rmSync(target);
        fs.symlinkSync(path.join(data.game, 'elsewhere.txt'), target);
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({
                schemaVersion: 1,
                transactionId: '123-456',
                state: 'patched',
                operations: [{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]
            })
        );

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.lstatSync(target).isSymbolicLink()).toBe(true);
        expect(fs.readFileSync(backup, 'utf8')).toBe('original-backup');
    });

    it('refuses to remove a hard-linked target during recovery', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        fs.linkSync(target, path.join(data.game, 'data', 'second-name.txt'));
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({
                schemaVersion: 1,
                transactionId: '123-456',
                state: 'patched',
                operations: [{ type: 'remove', target: 'data/target.txt', state: 'applied' }]
            })
        );

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.existsSync(target)).toBe(true);
    });

    it('treats a broken linked backup as an invalid backup, not as missing', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const backupRoot = path.join(data.game, '.deltamod-community-patch-backups', '123-456');
        const backup = path.join(backupRoot, 'data', 'target.txt');
        fs.mkdirSync(path.dirname(backup), { recursive: true });
        fs.symlinkSync(path.join(backupRoot, 'missing-target'), backup);
        const journalPath = path.join(data.game, '.deltamod-community-patch-journal.json');
        fs.writeFileSync(journalPath, JSON.stringify({
            schemaVersion: 1,
            transactionId: '123-456',
            state: 'patched',
            operations: [{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'pending' }]
        }));

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.existsSync(journalPath)).toBe(true);
    });

    it('rejects an applied restore whose backup parent is missing', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'target.txt');
        fs.writeFileSync(
            path.join(data.game, '.deltamod-community-patch-journal.json'),
            JSON.stringify({
                schemaVersion: 1,
                transactionId: '123-456',
                state: 'patched',
                operations: [{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]
            })
        );

        expect(() => restore(data.game)).toThrow(/journal is invalid/i);
        expect(fs.readFileSync(target, 'utf8')).toBe('original');
    });
});
