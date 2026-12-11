// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');
const { resolveWithin } = require('../security/PathSecurity');
const { parseLegacyJson, writeJsonAtomicSync } = require('./AtomicStore');

const SCHEMA_VERSION = 1;
const MAX_HASH_CACHE_BYTES = 64 * 1024 * 1024;

function emptyCache() {
    return { schemaVersion: SCHEMA_VERSION, entries: {} };
}

function cacheMetadataChanged(before, after) {
    return before.size !== after.size
        || before.mtimeMs !== after.mtimeMs
        || before.dev !== after.dev
        || before.ino !== after.ino
        || before.nlink !== after.nlink;
}

function readHashCacheText(cachePath) {
    let before;
    try {
        before = fs.lstatSync(cachePath);
    } catch {
        return null;
    }
    if (!before.isFile() || before.isSymbolicLink() || before.nlink !== 1
        || before.size > MAX_HASH_CACHE_BYTES) {
        return null;
    }

    let descriptor;
    try {
        descriptor = fs.openSync(cachePath, 'r');
    } catch {
        return null;
    }
    try {
        const openedBefore = fs.fstatSync(descriptor);
        if (!openedBefore.isFile() || openedBefore.nlink !== 1
            || cacheMetadataChanged(before, openedBefore)) return null;
        const size = openedBefore.size;
        const buffer = Buffer.allocUnsafe(Math.max(1, size));
        let bytesReadTotal = 0;
        while (bytesReadTotal < size) {
            const bytesRead = fs.readSync(descriptor, buffer, bytesReadTotal, size - bytesReadTotal, null);
            if (bytesRead === 0) break;
            bytesReadTotal += bytesRead;
        }
        if (bytesReadTotal !== size) return null;
        const openedAfter = fs.fstatSync(descriptor);
        const after = fs.lstatSync(cachePath);
        if (cacheMetadataChanged(openedBefore, openedAfter) || cacheMetadataChanged(openedAfter, after)) {
            return null;
        }
        return new TextDecoder('utf8', { fatal: true }).decode(buffer.subarray(0, bytesReadTotal));
    } catch {
        return null;
    } finally {
        fs.closeSync(descriptor);
    }
}

function validCacheEntries(entries) {
    if (!entries || typeof entries !== 'object' || Array.isArray(entries)) return false;
    return Object.values(entries).every(entry => entry
        && typeof entry === 'object'
        && !Array.isArray(entry)
        && typeof entry.signature === 'string'
        && typeof entry.sha256 === 'string');
}

function loadHashCache(cachePath) {
    const text = readHashCacheText(cachePath);
    if (text === null) return emptyCache();
    let cache;
    try {
        cache = parseLegacyJson(text);
    } catch {
        return emptyCache();
    }
    if (!cache || cache.schemaVersion !== SCHEMA_VERSION || !validCacheEntries(cache.entries)) {
        return emptyCache();
    }
    return cache;
}

function normalizedKey(relativePath) {
    const normalized = String(relativePath).replace(/\\/g, '/');
    return process.platform === 'win32' ? normalized.toLowerCase() : normalized;
}

function unsafeGameFile(relativePath, detail = 'cannot be hashed safely') {
    const error = new Error(`Game file ${detail}: ${relativePath}`);
    error.code = 'UNSAFE_GAME_HASH_SOURCE';
    return error;
}

function metadataChanged(before, after) {
    return before.size !== after.size
        || before.mtimeMs !== after.mtimeMs
        || before.dev !== after.dev
        || before.ino !== after.ino;
}

function safeGameFileMetadata(gameRoot, relativePath) {
    const target = resolveWithin(gameRoot, String(relativePath), { mustExist: true });
    const root = path.resolve(gameRoot);
    const rootStats = fs.lstatSync(root);
    if (!rootStats.isDirectory() || rootStats.isSymbolicLink()) {
        throw unsafeGameFile(relativePath);
    }

    const relative = path.relative(root, target);
    const segments = relative.split(path.sep).filter(Boolean);
    if (!segments.length) throw unsafeGameFile(relativePath);

    let current = root;
    let stats = null;
    for (const [index, segment] of segments.entries()) {
        current = path.join(current, segment);
        stats = fs.lstatSync(current);
        if (stats.isSymbolicLink()) throw unsafeGameFile(relativePath);
        if (index + 1 < segments.length && !stats.isDirectory()) throw unsafeGameFile(relativePath);
    }
    if (!stats.isFile() || stats.nlink !== 1) throw unsafeGameFile(relativePath);
    return { target, relative, stats };
}

function hashFileStable(target, relativePath) {
    const pathBefore = fs.lstatSync(target);
    const fd = fs.openSync(target, 'r');
    try {
        const openedBefore = fs.fstatSync(fd);
        if (metadataChanged(pathBefore, openedBefore)) {
            throw unsafeGameFile(relativePath, 'changed before it could be hashed');
        }

        const hasher = crypto.createHash('sha256');
        const buffer = Buffer.allocUnsafe(64 * 1024);
        for (;;) {
            const bytesRead = fs.readSync(fd, buffer, 0, buffer.length, null);
            if (bytesRead === 0) break;
            hasher.update(buffer.subarray(0, bytesRead));
        }

        const openedAfter = fs.fstatSync(fd);
        const pathAfter = fs.lstatSync(target);
        if (metadataChanged(openedBefore, openedAfter)
            || metadataChanged(openedAfter, pathAfter)
            || pathAfter.nlink !== 1) {
            throw unsafeGameFile(relativePath, 'changed while it was being hashed');
        }
        return {
            signature: `${openedAfter.size}:${openedAfter.mtimeMs}`,
            sha256: hasher.digest('hex')
        };
    } finally {
        fs.closeSync(fd);
    }
}

function scanMetadata(filePath) {
    const stats = fs.lstatSync(filePath, { bigint: true });
    return {
        dev: stats.dev,
        ino: stats.ino,
        size: stats.size,
        mtimeNs: stats.mtimeNs
    };
}

function scanMetadataChanged(before, after) {
    return before.size !== after.size
        || before.mtimeNs !== after.mtimeNs
        || before.dev !== after.dev
        || before.ino !== after.ino;
}

function listGameFiles(root, options = {}) {
    const readdirSync = options.readdirSync || fs.readdirSync;
    const files = [];
    const directories = [root];
    while (directories.length) {
        const directory = directories.pop();
        const beforeStats = fs.lstatSync(directory);
        if (!beforeStats.isDirectory() || beforeStats.isSymbolicLink()) {
            throw new Error('A directory changed while it was being scanned.');
        }
        const before = scanMetadata(directory);
        const entries = readdirSync(directory, { withFileTypes: true });
        for (const entry of entries) {
            const absolute = path.join(directory, entry.name);
            const stats = fs.lstatSync(absolute);
            if (stats.isSymbolicLink()) continue;
            if (stats.isDirectory()) directories.push(absolute);
            else if (stats.isFile() && stats.nlink === 1) files.push(absolute);
        }
        const afterStats = fs.lstatSync(directory);
        if (!afterStats.isDirectory() || afterStats.isSymbolicLink()
            || scanMetadataChanged(before, scanMetadata(directory))) {
            throw new Error('A directory changed while it was being scanned.');
        }
    }
    return files;
}

function hashGameFile(gameRoot, relativePath, cache) {
    const { target, relative, stats } = safeGameFileMetadata(gameRoot, relativePath);
    const key = normalizedKey(relative);
    const signature = `${stats.size}:${stats.mtimeMs}`;
    const existing = cache.entries[key];
    if (existing?.signature === signature && /^[a-f0-9]{64}$/i.test(existing.sha256 || '')) {
        return { sha256: existing.sha256, updated: false };
    }

    const hashed = hashFileStable(target, String(relativePath));
    cache.entries[key] = { signature: hashed.signature, sha256: hashed.sha256 };
    return { sha256: hashed.sha256, updated: true };
}

function saveHashCache(cachePath, cache) {
    cache.schemaVersion = SCHEMA_VERSION;
    writeJsonAtomicSync(cachePath, cache);
}

module.exports = {
    SCHEMA_VERSION,
    emptyCache,
    loadHashCache,
    hashGameFile,
    listGameFiles,
    saveHashCache
};
