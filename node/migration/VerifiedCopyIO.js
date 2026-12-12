'use strict';

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');
const { ProfileMigrationError } = require('./ProfileMigrationError');

function checkCancelled(signal) {
    if (signal?.aborted) {
        throw new ProfileMigrationError('IMPORT_CANCELLED', 'The Deltamod profile import was cancelled.');
    }
}


function validateCopySourceStats(stats, source) {
    if (!stats.isFile() || stats.isSymbolicLink()) {
        throw new ProfileMigrationError(
            'UNSAFE_PROFILE_ENTRY',
            `The source profile entry is not a regular file: ${source}`,
            { source }
        );
    }
    if (stats.nlink !== 1n) {
        throw new ProfileMigrationError(
            'UNSAFE_PROFILE_ENTRY',
            `The source profile entry is a hardlink: ${source}`,
            { source }
        );
    }
}

function copySourceStatsChanged(before, after) {
    return before.dev !== after.dev
        || before.ino !== after.ino
        || before.nlink !== after.nlink
        || before.size !== after.size
        || before.mtimeMs !== after.mtimeMs;
}

async function readRegularFileVerified(filePath, maxBytes, signal) {
    const pathBefore = await fs.promises.lstat(filePath, { bigint: true });
    validateCopySourceStats(pathBefore, filePath);
    const input = await fs.promises.open(filePath, 'r');
    try {
        const openedBefore = await input.stat({ bigint: true });
        validateCopySourceStats(openedBefore, filePath);
        if (copySourceStatsChanged(pathBefore, openedBefore)) {
            throw new ProfileMigrationError(
                'UNSAFE_PROFILE_ENTRY',
                `The source profile entry changed before it could be read: ${filePath}`,
                { source: filePath }
            );
        }

        const buffer = Buffer.allocUnsafe(1024 * 1024);
        const chunks = [];
        let position = 0;
        for (;;) {
            checkCancelled(signal);
            const { bytesRead } = await input.read(buffer, 0, buffer.length, position);
            if (bytesRead === 0) break;
            position += bytesRead;
            if (position > maxBytes) {
                throw new ProfileMigrationError(
                    'UNSAFE_PROFILE_ENTRY',
                    `The source credential exceeds the supported size limit: ${filePath}`,
                    { source: filePath }
                );
            }
            chunks.push(Buffer.from(buffer.subarray(0, bytesRead)));
        }

        const openedAfter = await input.stat({ bigint: true });
        const pathAfter = await fs.promises.lstat(filePath, { bigint: true });
        validateCopySourceStats(openedAfter, filePath);
        validateCopySourceStats(pathAfter, filePath);
        if (copySourceStatsChanged(openedBefore, openedAfter)
            || copySourceStatsChanged(openedAfter, pathAfter)) {
            throw new ProfileMigrationError(
                'UNSAFE_PROFILE_ENTRY',
                `The source profile entry changed while it was being read: ${filePath}`,
                { source: filePath }
            );
        }
        return Buffer.concat(chunks, position);
    } finally {
        await input.close().catch(() => {});
    }
}

async function copyFileExclusiveVerified(source, destination, signal) {
    const pathBefore = await fs.promises.lstat(source, { bigint: true });
    validateCopySourceStats(pathBefore, source);
    const input = await fs.promises.open(source, 'r');
    let output;
    let created = false;
    try {
        const openedBefore = await input.stat({ bigint: true });
        validateCopySourceStats(openedBefore, source);
        if (copySourceStatsChanged(pathBefore, openedBefore)) {
            throw new ProfileMigrationError(
                'UNSAFE_PROFILE_ENTRY',
                `The source profile entry changed before it could be copied: ${source}`,
                { source }
            );
        }
        const sourceMode = typeof openedBefore.mode === 'bigint'
            ? Number(openedBefore.mode & 0o777n)
            : openedBefore.mode & 0o777;
        output = await fs.promises.open(destination, 'wx', sourceMode);
        created = true;
        const buffer = Buffer.allocUnsafe(1024 * 1024);
        let position = 0;
        for (;;) {
            checkCancelled(signal);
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
                    throw new ProfileMigrationError(
                        'COPY_FAILED',
                        `Could not finish writing ${destination}`,
                        { source, destination }
                    );
                }
                written += bytesWritten;
            }
            position += bytesRead;
        }
        await output.sync();
        const openedAfter = await input.stat({ bigint: true });
        const pathAfter = await fs.promises.lstat(source, { bigint: true });
        validateCopySourceStats(openedAfter, source);
        validateCopySourceStats(pathAfter, source);
        if (copySourceStatsChanged(openedBefore, openedAfter)
            || copySourceStatsChanged(openedAfter, pathAfter)) {
            throw new ProfileMigrationError(
                'UNSAFE_PROFILE_ENTRY',
                `The source profile entry changed while it was being copied: ${source}`,
                { source }
            );
        }
    } catch (error) {
        if (created) {
            if (output) {
                await output.close().catch(() => {});
                output = null;
            }
            await fs.promises.rm(destination, { force: true }).catch(() => {});
        }
        throw error;
    } finally {
        if (output) await output.close().catch(() => {});
        await input.close().catch(() => {});
    }
}

async function copyFileWithRetries(source, destination, options) {
    const attempts = Math.max(1, options.retries ?? 3);
    let lastError;

    for (let attempt = 1; attempt <= attempts; attempt++) {
        checkCancelled(options.signal);
        try {
            await fs.promises.mkdir(path.dirname(destination), { recursive: true });
            await copyFileExclusiveVerified(source, destination, options.signal);
            return;
        } catch (error) {
            lastError = error;
            if (!['EIO', 'EBUSY', 'EPERM', 'EACCES'].includes(error.code) || attempt === attempts) break;
            await new Promise(resolve => setTimeout(resolve, 150 * attempt));
        }
    }

    throw new ProfileMigrationError(
        'COPY_FAILED',
        `Failed to copy ${source}: ${lastError.message}`,
        { source, destination, cause: lastError.code }
    );
}

async function hashFile(filePath, signal) {
    const pathBefore = await fs.promises.lstat(filePath, { bigint: true });
    validateCopySourceStats(pathBefore, filePath);
    const input = await fs.promises.open(filePath, 'r');
    try {
        const openedBefore = await input.stat({ bigint: true });
        validateCopySourceStats(openedBefore, filePath);
        if (copySourceStatsChanged(pathBefore, openedBefore)) {
            throw new ProfileMigrationError(
                'UNSAFE_PROFILE_ENTRY',
                `The source profile entry changed before it could be hashed: ${filePath}`,
                { source: filePath }
            );
        }
        const hash = crypto.createHash('sha256');
        const buffer = Buffer.allocUnsafe(1024 * 1024);
        let position = 0;
        for (;;) {
            checkCancelled(signal);
            const { bytesRead } = await input.read(buffer, 0, buffer.length, position);
            if (bytesRead === 0) break;
            hash.update(buffer.subarray(0, bytesRead));
            position += bytesRead;
        }
        const openedAfter = await input.stat({ bigint: true });
        const pathAfter = await fs.promises.lstat(filePath, { bigint: true });
        validateCopySourceStats(openedAfter, filePath);
        validateCopySourceStats(pathAfter, filePath);
        if (copySourceStatsChanged(openedBefore, openedAfter)
            || copySourceStatsChanged(openedAfter, pathAfter)) {
            throw new ProfileMigrationError(
                'UNSAFE_PROFILE_ENTRY',
                `The source profile entry changed while it was being hashed: ${filePath}`,
                { source: filePath }
            );
        }
        return hash.digest('hex');
    } finally {
        await input.close().catch(() => {});
    }
}

async function filesMatch(first, second) {
    if (!fs.existsSync(first) || !fs.existsSync(second)) return false;
    const [firstStats, secondStats] = await Promise.all([
        fs.promises.stat(first),
        fs.promises.stat(second)
    ]);
    if (firstStats.size !== secondStats.size) return false;
    const [firstHash, secondHash] = await Promise.all([hashFile(first), hashFile(second)]);
    return firstHash === secondHash;
}


module.exports = {
    checkCancelled,
    validateCopySourceStats,
    copySourceStatsChanged,
    readRegularFileVerified,
    copyFileExclusiveVerified,
    copyFileWithRetries,
    hashFile,
    filesMatch
};
