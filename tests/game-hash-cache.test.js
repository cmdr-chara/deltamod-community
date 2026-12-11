// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const os = require('os');
const path = require('path');
const crypto = require('crypto');
const { afterEach, describe, expect, it } = globalThis;
const {
    emptyCache,
    loadHashCache,
    hashGameFile,
    listGameFiles,
    saveHashCache
} = require('../node/storage/GameHashCache');

const roots = [];

afterEach(() => {
    while (roots.length) fs.rmSync(roots.pop(), { recursive: true, force: true });
});

function fixture() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-hash-cache-'));
    roots.push(root);
    const game = path.join(root, 'game');
    fs.mkdirSync(game);
    fs.writeFileSync(path.join(game, 'data.win'), 'game data');
    return { root, game, cachePath: path.join(root, 'profile', '_game-hashes.json') };
}

describe('Community game hash cache', () => {
    it('rejects a directory mutated while it is being scanned', () => {
        const data = fixture();
        const originalReaddir = fs.readdirSync;
        let mutated = false;
        const readdirSync = (directory, options) => {
            const entries = originalReaddir(directory, options);
            if (!mutated && directory === data.game) {
                mutated = true;
                fs.writeFileSync(path.join(data.game, 'mutated.win'), 'new file');
            }
            return entries;
        };

        expect(() => listGameFiles(data.game, { readdirSync })).toThrow(/directory changed/i);
    });

    it('ignores linked, oversized, or malformed hash caches', () => {
        const data = fixture();
        fs.mkdirSync(path.dirname(data.cachePath), { recursive: true });
        const outside = path.join(data.root, 'outside-cache.json');
        fs.writeFileSync(outside, JSON.stringify({ schemaVersion: 1, entries: {} }));
        fs.symlinkSync(outside, data.cachePath);
        expect(loadHashCache(data.cachePath)).toEqual(emptyCache());
        fs.rmSync(data.cachePath);

        fs.linkSync(outside, data.cachePath);
        expect(loadHashCache(data.cachePath)).toEqual(emptyCache());
        fs.rmSync(data.cachePath);

        const oversized = path.join(data.root, 'oversized-cache.json');
        fs.writeFileSync(oversized, Buffer.alloc(64 * 1024 * 1024 + 1, 32));
        expect(loadHashCache(oversized)).toEqual(emptyCache());

        const malformed = path.join(data.root, 'malformed-cache.json');
        fs.writeFileSync(malformed, JSON.stringify({ schemaVersion: 1, entries: null }));
        expect(loadHashCache(malformed)).toEqual(emptyCache());
    });

    it('stores hashes in the Community profile instead of beside game files', () => {
        const data = fixture();
        const cache = emptyCache();
        const result = hashGameFile(data.game, 'data.win', cache);
        saveHashCache(data.cachePath, cache);

        expect(result.sha256).toBe(crypto.createHash('sha256').update('game data').digest('hex'));
        expect(fs.existsSync(path.join(data.game, 'data.win.hash'))).toBe(false);
        expect(loadHashCache(data.cachePath).entries['data.win'].sha256).toBe(result.sha256);
    });

    it('rejects traversal outside the game root', () => {
        const data = fixture();
        expect(() => hashGameFile(data.game, '../outside', emptyCache())).toThrow(/traversal|escapes/i);
    });

    it('rejects linked path components even when they stay inside the game root', () => {
        const data = fixture();
        const realDirectory = path.join(data.game, 'real');
        fs.mkdirSync(realDirectory);
        fs.writeFileSync(path.join(realDirectory, 'data.win'), 'game data');
        try {
            fs.symlinkSync(realDirectory, path.join(data.game, 'linked'), 'dir');
        } catch {
            return;
        }

        expect(() => hashGameFile(data.game, path.join('linked', 'data.win'), emptyCache()))
            .toThrow(/cannot be hashed safely/i);
    });

    it('rejects hard-linked game files', () => {
        const data = fixture();
        fs.linkSync(path.join(data.game, 'data.win'), path.join(data.game, 'hardlinked.win'));
        expect(() => hashGameFile(data.game, 'hardlinked.win', emptyCache()))
            .toThrow(/cannot be hashed safely/i);
    });

    it('detects mutation while hashing instead of caching mixed bytes', () => {
        const data = fixture();
        const target = path.join(data.game, 'data.win');
        const originalReadSync = fs.readSync;
        let mutated = false;
        fs.readSync = function readSyncAndMutate(fd, buffer, offset, length, position) {
            const bytesRead = originalReadSync.call(fs, fd, buffer, offset, length, position);
            if (!mutated) {
                fs.appendFileSync(target, ' mutation');
                mutated = true;
            }
            return bytesRead;
        };
        try {
            expect(() => hashGameFile(data.game, 'data.win', emptyCache()))
                .toThrow(/changed while it was being hashed/i);
        } finally {
            fs.readSync = originalReadSync;
        }
    });

    it('invalidates a cached hash when the file changes', async () => {
        const data = fixture();
        const cache = emptyCache();
        const first = hashGameFile(data.game, 'data.win', cache);
        await new Promise(resolve => setTimeout(resolve, 10));
        fs.writeFileSync(path.join(data.game, 'data.win'), 'changed game data');
        const second = hashGameFile(data.game, 'data.win', cache);
        expect(first.sha256).not.toBe(second.sha256);
        expect(second.updated).toBe(true);
    });

    it('reuses only a valid digest with a matching safe file signature', () => {
        const data = fixture();
        const cache = emptyCache();
        hashGameFile(data.game, 'data.win', cache);
        cache.entries['data.win'].sha256 = '0'.repeat(64);

        expect(hashGameFile(data.game, 'data.win', cache)).toEqual({
            sha256: '0'.repeat(64),
            updated: false
        });

        cache.entries['data.win'].sha256 = 'malformed';
        const refreshed = hashGameFile(data.game, 'data.win', cache);
        expect(refreshed.updated).toBe(true);
        expect(refreshed.sha256).toMatch(/^[a-f0-9]{64}$/);
    });
});
