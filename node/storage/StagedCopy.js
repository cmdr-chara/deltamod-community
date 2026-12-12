// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');
const { runNativeStagedCopy } = require('./NativeStagedCopy');
const { validateRelativePath } = require('../security/PathSecurity');

const MAX_SOURCE_ENTRIES = 50_000;
const MAX_SOURCE_PATH_BYTES = 32_768;
class StagedCopyError extends Error {
    constructor(code, message, details = {}) {
        super(message);
        this.name = 'StagedCopyError';
        this.code = code;
        this.details = details;
    }
}

function validOperationId(value) {
    return typeof value === 'string' && /^[A-Za-z0-9_-]{1,128}$/.test(value);
}

function safeInteger(value) {
    return Number.isSafeInteger(value) && value >= 0;
}

function invalidCopyArguments() {
    return new StagedCopyError(
        'INVALID_COPY_ARGUMENTS',
        'The staged copy arguments are invalid.'
    );
}

function checkCancelled(signal) {
    if (signal?.aborted) {
        throw new StagedCopyError('COPY_CANCELLED', 'The import was cancelled.');
    }
}

async function lstatOrNull(target) {
    try {
        return await fs.promises.lstat(target);
    } catch (error) {
        if (error.code === 'ENOENT') return null;
        throw error;
    }
}

function sameDirectorySnapshot(left, right) {
    return left.isDirectory() && right.isDirectory() && !left.isSymbolicLink() && !right.isSymbolicLink()
        && left.dev === right.dev && left.ino === right.ino && left.birthtimeMs === right.birthtimeMs;
}

function sourceSnapshot(stats, type) {
    return {
        dev: stats.dev,
        ino: stats.ino,
        size: stats.size,
        mtimeMs: stats.mtimeMs,
        nlink: stats.nlink,
        mode: stats.mode,
        type
    };
}

function sameSourceSnapshot(left, right) {
    return left.type === right.type
        && left.dev === right.dev
        && left.ino === right.ino
        && left.size === right.size
        && left.mtimeMs === right.mtimeMs
        && left.nlink === right.nlink
        && left.mode === right.mode;
}

function validateSourceName(name, absolute) {
    let normalized;
    try {
        normalized = validateRelativePath(name);
    } catch {
        normalized = null;
    }
    if (normalized !== name || normalized.split(path.sep).length !== 1) {
        throw new StagedCopyError(
            'SOURCE_ENTRY_UNSUPPORTED',
            `Unsafe source entry name: ${name}`,
            { source: absolute }
        );
    }
}

function sourceOverflow(absolute) {
    return new StagedCopyError(
        'SOURCE_OVERFLOW',
        'Source size or count exceeds the supported limit.',
        { source: absolute }
    );
}

async function inspectSourceTreeInternal(sourceRoot, signal) {
    const source = path.resolve(sourceRoot);
    const stats = await fs.promises.lstat(source);
    if (!stats.isDirectory() || stats.isSymbolicLink()) {
        throw new StagedCopyError('SOURCE_NOT_DIRECTORY', 'The selected source is not a directory.', { source });
    }

    const files = [];
    const queue = [{ absolute: source, relative: '' }];
    let totalBytes = 0;
    while (queue.length) {
        checkCancelled(signal);
        const current = queue.pop();
        let entries;
        try {
            entries = await fs.promises.readdir(current.absolute, { withFileTypes: true });
        } catch (error) {
            throw new StagedCopyError(
                'SOURCE_UNREADABLE',
                `Cannot read the source directory: ${current.absolute}`,
                { source: current.absolute, cause: error.code }
            );
        }

        for (const entry of entries) {
            checkCancelled(signal);
            validateSourceName(entry.name, path.join(current.absolute, entry.name));
            const absolute = path.join(current.absolute, entry.name);
            const relative = path.join(current.relative, entry.name);
            if (Buffer.byteLength(relative.replaceAll(path.sep, '/'), 'utf8') > MAX_SOURCE_PATH_BYTES
                || files.length >= MAX_SOURCE_ENTRIES) {
                throw sourceOverflow(absolute);
            }
            const entryStats = await fs.promises.lstat(absolute);
            if (entryStats.isSymbolicLink() || (entryStats.isFile() && entryStats.nlink > 1)) {
                throw new StagedCopyError(
                    'SOURCE_LINK_BLOCKED',
                    `Linked or reparse-point source entries are not imported: ${relative}`,
                    { source: absolute }
                );
            }
            if (entryStats.isDirectory()) {
                files.push({
                    type: 'directory',
                    absolute,
                    relative,
                    size: 0,
                    snapshot: sourceSnapshot(entryStats, 'directory')
                });
                queue.push({ absolute, relative });
            } else if (entryStats.isFile()) {
                totalBytes += entryStats.size;
                if (!Number.isSafeInteger(entryStats.size) || !Number.isSafeInteger(totalBytes)) {
                    throw sourceOverflow(absolute);
                }
                files.push({
                    type: 'file',
                    absolute,
                    relative,
                    size: entryStats.size,
                    snapshot: sourceSnapshot(entryStats, 'file')
                });
            } else {
                throw new StagedCopyError(
                    'SOURCE_ENTRY_UNSUPPORTED',
                    `Unsupported source entry: ${relative}`,
                    { source: absolute }
                );
            }
        }
    }
    files.sort((a, b) => a.relative.localeCompare(b.relative));
    return {
        sourceRoot: source,
        entries: files,
        fileCount: files.filter(entry => entry.type === 'file').length,
        totalBytes,
        rootSnapshot: sourceSnapshot(stats, 'directory')
    };
}

function publicInventory(inventory) {
    return {
        sourceRoot: inventory.sourceRoot,
        entries: inventory.entries.map(({ snapshot, ...entry }) => entry),
        fileCount: inventory.fileCount,
        totalBytes: inventory.totalBytes
    };
}

async function inspectSourceTree(sourceRoot, signal) {
    return publicInventory(await inspectSourceTreeInternal(sourceRoot, signal));
}

async function verifySourceEntry(entry) {
    let stats;
    try {
        stats = await fs.promises.lstat(entry.absolute);
    } catch {
        throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source: entry.absolute });
    }
    if (stats.isSymbolicLink() || !sameSourceSnapshot(sourceSnapshot(stats, entry.type), entry.snapshot)) {
        throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source: entry.absolute });
    }
}

function sameInventoryShape(current, expected) {
    return current.fileCount === expected.fileCount
        && current.totalBytes === expected.totalBytes
        && current.entries.length === expected.entries.length
        && sameSourceSnapshot(current.rootSnapshot, expected.rootSnapshot)
        && current.entries.every((entry, index) => {
            const original = expected.entries[index];
            return entry.type === original.type
                && entry.relative === original.relative
                && entry.size === original.size
                && sameSourceSnapshot(entry.snapshot, original.snapshot);
        });
}

async function verifySourceTree(inventory) {
    let rootStats;
    try {
        rootStats = await fs.promises.lstat(inventory.sourceRoot);
    } catch {
        throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source: inventory.sourceRoot });
    }
    if (rootStats.isSymbolicLink() || !sameSourceSnapshot(sourceSnapshot(rootStats, 'directory'), inventory.rootSnapshot)) {
        throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source: inventory.sourceRoot });
    }
    for (const entry of inventory.entries) await verifySourceEntry(entry);
    let current;
    try {
        current = await inspectSourceTreeInternal(inventory.sourceRoot);
    } catch {
        throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source: inventory.sourceRoot });
    }
    if (!sameInventoryShape(current, inventory)) {
        throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source: inventory.sourceRoot });
    }
}

async function availableBytesFor(target) {
    let ancestor = path.resolve(target);
    while (!fs.existsSync(ancestor)) {
        const parent = path.dirname(ancestor);
        if (parent === ancestor) return null;
        ancestor = parent;
    }
    if (typeof fs.promises.statfs !== 'function') return null;
    const stats = await fs.promises.statfs(ancestor);
    return Number(stats.bavail) * Number(stats.bsize);
}

async function syncDirectory(target) {
    let handle;
    try {
        handle = await fs.promises.open(target, 'r');
        await handle.sync();
    } catch (error) {
        if (process.platform === 'win32' && ['EPERM', 'EACCES'].includes(error.code)) return;
        throw new StagedCopyError('COPY_FAILED', `Failed to synchronize directory: ${error.message}`, {
            source: target,
            operation: 'syncdir',
            cause: error.code
        });
    } finally {
        if (handle) await handle.close().catch(() => {});
    }
}

function stagedKey(relative) {
    return String(relative).replace(/\\/g, '/');
}

async function stagedDirectorySnapshot(target) {
    let stats;
    try {
        stats = await fs.promises.lstat(target);
    } catch {
        throw new StagedCopyError('STAGING_COLLISION', `The staged directory is missing or unsafe: ${target}`, { destination: target });
    }
    if (!stats.isDirectory() || stats.isSymbolicLink()) {
        throw new StagedCopyError('STAGING_COLLISION', `The staged directory is missing or unsafe: ${target}`, { destination: target });
    }
    return stats;
}

async function verifyStagedDirectory(target, expected) {
    const actual = await stagedDirectorySnapshot(target);
    if (!sameDirectorySnapshot(actual, expected)) {
        throw new StagedCopyError('STAGING_COLLISION', `The staged directory changed during copying: ${target}`, { destination: target });
    }
}

async function verifyStagedAncestors(staging, relative, stagingSnapshot, directorySnapshots) {
    await verifyStagedDirectory(staging, stagingSnapshot);
    const parts = stagedKey(relative).split('/').slice(0, -1);
    let key = '';
    for (const part of parts) {
        key = key ? `${key}/${part}` : part;
        const expected = directorySnapshots.get(key);
        if (!expected) {
            throw new StagedCopyError('STAGING_COLLISION', `The staged directory changed during copying: ${key}`, { destination: staging });
        }
        await verifyStagedDirectory(path.join(staging, ...key.split('/')), expected);
    }
}

async function copyFileWithProgress(source, destination, context) {
    const attempts = Math.max(1, context.retries ?? 3);
    let lastError;

    for (let attempt = 1; attempt <= attempts; attempt++) {
        checkCancelled(context.signal);
        if (context.verifyStaging) await context.verifyStaging();
        let input;
        let output;
        let created = false;

        try {
            await verifySourceEntry({
                absolute: source,
                type: 'file',
                snapshot: context.snapshot
            });
            input = await fs.promises.open(source, 'r');
            const opened = await input.stat();
            if (!sameSourceSnapshot(sourceSnapshot(opened, 'file'), context.snapshot)) {
                throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source });
            }
            output = await fs.promises.open(destination, 'wx', 0o600);
            created = true;

            const buffer = Buffer.allocUnsafe(1024 * 1024);
            let position = 0;
            for (;;) {
                checkCancelled(context.signal);
                const { bytesRead } = await input.read(buffer, 0, buffer.length, position);
                if (bytesRead === 0) break;
                let written = 0;
                while (written < bytesRead) {
                    const { bytesWritten } = await output.write(
                        buffer,
                        written,
                        bytesRead - written,
                        position + written
                    );
                    if (bytesWritten === 0) {
                        throw new StagedCopyError('COPY_FAILED', 'The copy could not be completely written.', {
                            source,
                            operation: 'copyfile'
                        });
                    }
                    written += bytesWritten;
                }
                position += bytesRead;
                if (position > context.expectedSize) {
                    throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source });
                }
                context.onProgress?.({
                    operationId: context.operationId,
                    phase: 'copy',
                    completed: context.completedBytes + position,
                    total: context.totalBytes,
                    currentItem: context.currentItem
                });
            }
            if (position !== context.expectedSize) {
                throw new StagedCopyError('SOURCE_CHANGED', 'The source changed during copying.', { source });
            }
            await output.sync();
            await output.close();
            output = null;
            await input.close();
            input = null;
            await verifySourceEntry({
                absolute: source,
                type: 'file',
                snapshot: context.snapshot
            });
            if (process.platform !== 'win32') {
                await fs.promises.chmod(destination, 0o600 | (context.sourceMode & 0o111));
            }
            return;
        } catch (error) {
            lastError = error;
            if (output) {
                await output.close().catch(() => {});
                output = null;
            }
            if (input) {
                await input.close().catch(() => {});
                input = null;
            }
            if (created) await fs.promises.rm(destination, { force: true }).catch(() => {});
            if (error.code === 'COPY_CANCELLED' || error.code === 'SOURCE_CHANGED') throw error;
            if (!['EIO', 'EBUSY', 'EPERM', 'EACCES'].includes(error.code) || attempt === attempts) break;
            await new Promise(resolve => setTimeout(resolve, 150 * attempt));
        }
    }

    throw new StagedCopyError(
        'COPY_FAILED',
        `Failed to copy ${context.currentItem}: ${lastError.message}`,
        { source, destination, operation: 'copyfile', cause: lastError.code }
    );
}

async function copyDirectoryAtomic(options) {
    const destination = path.resolve(options.destination);
    const operationId = options.operationId || crypto.randomUUID();
    const retries = Math.max(1, options.retries ?? 3);
    const availableBytes = options.availableBytes ?? await availableBytesFor(path.dirname(destination));
    if (!validOperationId(operationId)
        || !Number.isSafeInteger(retries) || retries > 10
        || (availableBytes !== null && !safeInteger(availableBytes))) {
        throw invalidCopyArguments();
    }
    if (await lstatOrNull(destination)) {
        throw new StagedCopyError(
            'DESTINATION_EXISTS',
            `The destination already exists: ${destination}`,
            { destination }
        );
    }

    const inventory = await inspectSourceTreeInternal(options.source, options.signal);
    const requiredBytes = inventory.totalBytes + Math.min(256 * 1024 * 1024, Math.ceil(inventory.totalBytes * 0.05));
    if (availableBytes !== null && availableBytes < requiredBytes) {
        throw new StagedCopyError(
            'INSUFFICIENT_SPACE',
            `Not enough free space. Required: ${requiredBytes} bytes; available: ${availableBytes} bytes.`,
            { requiredBytes, availableBytes, destination }
        );
    }

    const staging = path.join(
        path.dirname(destination),
        `.${path.basename(destination)}.importing-${operationId}`
    );
    const destinationParent = path.dirname(destination);
    const parentSnapshot = await fs.promises.lstat(destinationParent);
    if (!parentSnapshot.isDirectory() || parentSnapshot.isSymbolicLink()) {
        throw new StagedCopyError('DESTINATION_PARENT_CHANGED', 'The destination parent is not a safe directory.', { destination });
    }
    if (await lstatOrNull(staging)) {
        throw new StagedCopyError('STAGING_COLLISION', `The staging path already exists: ${staging}`, { destination: staging });
    }
    await fs.promises.mkdir(staging);
    const stagingSnapshot = await stagedDirectorySnapshot(staging);
    const directorySnapshots = new Map();
    let completedBytes = 0;

    try {
        for (const entry of inventory.entries) {
            checkCancelled(options.signal);
            const stagedPath = path.join(staging, entry.relative);
            if (entry.type === 'directory') {
                await verifyStagedAncestors(staging, entry.relative, stagingSnapshot, directorySnapshots);
                try {
                    await fs.promises.mkdir(stagedPath);
                } catch (error) {
                    throw new StagedCopyError('COPY_FAILED', `Failed to create staged directory: ${error.message}`, {
                        destination: stagedPath,
                        operation: 'mkdir',
                        cause: error.code
                    });
                }
                directorySnapshots.set(stagedKey(entry.relative), await stagedDirectorySnapshot(stagedPath));
                continue;
            }
            await verifyStagedAncestors(staging, entry.relative, stagingSnapshot, directorySnapshots);
            await copyFileWithProgress(entry.absolute, stagedPath, {
                operationId,
                signal: options.signal,
                retries,
                completedBytes,
                totalBytes: inventory.totalBytes,
                currentItem: entry.relative,
                expectedSize: entry.size,
                snapshot: entry.snapshot,
                sourceMode: entry.snapshot.mode,
                onProgress: options.onProgress,
                verifyStaging: () => verifyStagedAncestors(staging, entry.relative, stagingSnapshot, directorySnapshots)
            });
            completedBytes += entry.size;
        }
        checkCancelled(options.signal);
        await verifySourceTree(inventory);
        await verifyStagedDirectory(staging, stagingSnapshot);
        for (const entry of inventory.entries) {
            if (entry.type === 'directory') {
                const expected = directorySnapshots.get(stagedKey(entry.relative));
                if (!expected) {
                    throw new StagedCopyError('STAGING_COLLISION', `The staged directory changed during copying: ${entry.relative}`, { destination: staging });
                }
                await verifyStagedDirectory(path.join(staging, entry.relative), expected);
            }
        }
        options.onProgress?.({
            operationId,
            phase: 'commit',
            completed: inventory.totalBytes,
            total: inventory.totalBytes,
            currentItem: path.basename(destination)
        });
        const currentParent = await fs.promises.lstat(destinationParent);
        if (!sameDirectorySnapshot(parentSnapshot, currentParent)) {
            throw new StagedCopyError('DESTINATION_PARENT_CHANGED', 'The destination parent changed during copying.', { destination });
        }
        if (await lstatOrNull(destination)) {
            throw new StagedCopyError('DESTINATION_EXISTS', `The destination already exists: ${destination}`, { destination });
        }
        for (const entry of [...inventory.entries].reverse()) {
            if (entry.type === 'directory') await syncDirectory(path.join(staging, entry.relative));
        }
        await syncDirectory(staging);
        await syncDirectory(destinationParent);
        await fs.promises.rename(staging, destination);
        await syncDirectory(destinationParent);
        return { operationId, destination, ...publicInventory(inventory), availableBytes, requiredBytes };
    } catch (error) {
        try {
            const currentParent = await fs.promises.lstat(destinationParent);
            if (sameDirectorySnapshot(parentSnapshot, currentParent)) {
                await fs.promises.rm(staging, { recursive: true, force: true });
            }
        } catch {}
        throw error;
    }
}

const copyDirectoryAtomicFallback = copyDirectoryAtomic;

async function copyDirectoryAtomicNativeFirst(options) {
    const destination = path.resolve(options.destination);
    const operationId = options.operationId || crypto.randomUUID();
    const availableBytes = options.availableBytes ?? await availableBytesFor(path.dirname(destination));
    const native = runNativeStagedCopy({ ...options, operationId, availableBytes });
    if (native === null) return copyDirectoryAtomicFallback({ ...options, operationId, availableBytes });
    const inventory = await native;
    const requiredBytes = inventory.totalBytes + Math.min(256 * 1024 * 1024, Math.ceil(inventory.totalBytes * 0.05));
    return { operationId, destination, ...inventory, availableBytes, requiredBytes };
}

module.exports = {
    StagedCopyError,
    inspectSourceTree,
    availableBytesFor,
    copyDirectoryAtomic: copyDirectoryAtomicNativeFirst,
    copyDirectoryAtomicFallback
};
