// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

const MAX_STAGED_ARTIFACT_BYTES = 8n * 1024n * 1024n * 1024n;
const MAX_STAGED_TOTAL_BYTES = 32n * 1024n * 1024n * 1024n;
const MAX_SCRIPT_RESOURCE_ENTRIES = 50_000;
const MAX_SCRIPT_RESOURCE_DEPTH = 32;
const MAX_SCRIPT_RESOURCE_PATH_BYTES = 32_768;

function assertPatchFile(filePath, description) {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile() || stat.isSymbolicLink()) {
        throw new Error(`${description} is not a regular file.`);
    }
    if (stat.nlink > 1) {
        throw new Error(`${description} is a hardlink and cannot be patched safely.`);
    }
}

function verifyPatchSourceHash(patch) {
    if (sha256File(patch.source) !== patch.sourceHash) {
        throw new Error(`Patch source "${patch.patch}" changed after it was approved.`);
    }
}

function patchOutputSize(filePath, description) {
    assertPatchFile(filePath, description);
    const size = fs.lstatSync(filePath, { bigint: true }).size;
    if (size > MAX_STAGED_ARTIFACT_BYTES) {
        throw new Error(`${description} exceeds the supported artifact size limit.`);
    }
    return size;
}


function inspectScriptResourceTree(directory) {
    const entries = [];
    let remainingBytes = Number(MAX_STAGED_TOTAL_BYTES);
    const visit = (current, relative = '', depth = 0) => {
        if (depth > MAX_SCRIPT_RESOURCE_DEPTH) {
            throw new Error(`Script resources exceed the nesting limit: ${relative || '.'}`);
        }
        for (const entry of fs.readdirSync(current, { withFileTypes: true }).sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0)) {
            if (entries.length >= MAX_SCRIPT_RESOURCE_ENTRIES) {
                throw new Error('Script resources exceed the supported entry limit.');
            }
            const absolute = path.join(current, entry.name);
            const childRelative = path.posix.join(relative, entry.name);
            if (Buffer.byteLength(childRelative, 'utf8') > MAX_SCRIPT_RESOURCE_PATH_BYTES || childRelative.includes('\0')) {
                throw new Error(`Script resource path exceeds the supported limit: ${childRelative}`);
            }
            const stat = fs.lstatSync(absolute);
            if (stat.isSymbolicLink()) throw new Error(`Script resources contain a symbolic link: ${childRelative}`);
            if (stat.isDirectory()) {
                entries.push({ type: 'directory', absolute, relative: childRelative });
                visit(absolute, childRelative, depth + 1);
            } else if (stat.isFile()) {
                if (stat.nlink !== 1) throw new Error(`Script resources contain a hardlink: ${childRelative}`);
                if (stat.size > remainingBytes) {
                    throw new Error('Script resources exceed the supported total size limit.');
                }
                remainingBytes -= stat.size;
                entries.push({ type: 'file', absolute, relative: childRelative });
            } else {
                throw new Error(`Script resources contain an unsupported file: ${childRelative}`);
            }
        }
    };
    visit(directory);
    return entries;
}

function treeSha256(directory) {
    const entries = inspectScriptResourceTree(directory)
        .filter(entry => entry.type === 'file')
        .map(entry => `${entry.relative}\0${sha256File(entry.absolute)}\n`);
    return crypto.createHash('sha256').update(entries.join('')).digest('hex');
}

function copyTreeSnapshot(source, destination) {
    fs.mkdirSync(destination, { recursive: true });
    for (const entry of inspectScriptResourceTree(source)) {
        const target = path.join(destination, ...entry.relative.split('/'));
        if (entry.type === 'directory') {
            fs.mkdirSync(target, { recursive: true });
            continue;
        }
        const stat = fs.lstatSync(entry.absolute);
        if (!stat.isFile() || stat.isSymbolicLink() || stat.nlink !== 1) {
            throw new Error(`Script resource changed while it was being staged: ${entry.relative}`);
        }
        copyPatchFileExclusive(entry.absolute, target, `Script resource "${entry.relative}"`);
    }
}

function hashedFileMetadataChanged(before, after) {
    return before.size !== after.size
        || before.mtimeNs !== after.mtimeNs
        || before.dev !== after.dev
        || before.ino !== after.ino;
}

function assertHashableFileMetadata(stat, filePath) {
    if (!stat.isFile() || stat.isSymbolicLink() || stat.nlink !== 1n) {
        throw new Error(`File cannot be hashed safely: ${filePath}`);
    }
}

function sha256File(filePath) {
    const pathBefore = fs.lstatSync(filePath, { bigint: true });
    assertHashableFileMetadata(pathBefore, filePath);
    const descriptor = fs.openSync(filePath, 'r');
    try {
        const openedBefore = fs.fstatSync(descriptor, { bigint: true });
        assertHashableFileMetadata(openedBefore, filePath);
        if (hashedFileMetadataChanged(pathBefore, openedBefore)) {
            throw new Error(`File changed before it could be hashed: ${filePath}`);
        }
        const hasher = crypto.createHash('sha256');
        const buffer = Buffer.allocUnsafe(1024 * 1024);
        for (;;) {
            const bytesRead = fs.readSync(descriptor, buffer, 0, buffer.length, null);
            if (bytesRead === 0) break;
            hasher.update(buffer.subarray(0, bytesRead));
        }
        const openedAfter = fs.fstatSync(descriptor, { bigint: true });
        const pathAfter = fs.lstatSync(filePath, { bigint: true });
        assertHashableFileMetadata(openedAfter, filePath);
        assertHashableFileMetadata(pathAfter, filePath);
        if (hashedFileMetadataChanged(openedBefore, openedAfter)
            || hashedFileMetadataChanged(openedAfter, pathAfter)) {
            throw new Error(`File changed while it was being hashed: ${filePath}`);
        }
        return hasher.digest('hex');
    } finally {
        fs.closeSync(descriptor);
    }
}


function copyPatchFileExclusive(source, target, description, expectedHash = null) {
    assertPatchFile(source, description);
    const before = fs.lstatSync(source, { bigint: true });
    if (before.size > MAX_STAGED_ARTIFACT_BYTES) {
        throw new Error(`${description} exceeds the supported artifact size limit.`);
    }

    let input = null;
    let output = null;
    let created = false;
    try {
        input = fs.openSync(source, 'r');
        const openedBefore = fs.fstatSync(input, { bigint: true });
        if (!openedBefore.isFile() || openedBefore.nlink !== 1n
            || openedBefore.dev !== before.dev || openedBefore.ino !== before.ino
            || openedBefore.size !== before.size || openedBefore.mtimeNs !== before.mtimeNs) {
            throw new Error(`${description} changed before it could be copied.`);
        }
        output = fs.openSync(target, 'wx', Number(before.mode & 0o777n));
        created = true;

        const hasher = crypto.createHash('sha256');
        const buffer = Buffer.allocUnsafe(1024 * 1024);
        let copied = 0n;
        for (;;) {
            const bytesRead = fs.readSync(input, buffer, 0, buffer.length, null);
            if (bytesRead === 0) break;
            copied += BigInt(bytesRead);
            if (copied > MAX_STAGED_ARTIFACT_BYTES) {
                throw new Error(`${description} exceeds the supported artifact size limit.`);
            }
            let written = 0;
            while (written < bytesRead) {
                written += fs.writeSync(output, buffer, written, bytesRead - written, null);
            }
            hasher.update(buffer.subarray(0, bytesRead));
        }
        fs.fsyncSync(output);

        const openedAfter = fs.fstatSync(input, { bigint: true });
        const pathAfter = fs.lstatSync(source, { bigint: true });
        if (openedAfter.dev !== openedBefore.dev || openedAfter.ino !== openedBefore.ino
            || openedAfter.size !== openedBefore.size || openedAfter.mtimeNs !== openedBefore.mtimeNs
            || pathAfter.dev !== openedBefore.dev || pathAfter.ino !== openedBefore.ino
            || pathAfter.size !== openedBefore.size || pathAfter.mtimeNs !== openedBefore.mtimeNs
            || pathAfter.nlink !== 1n) {
            throw new Error(`${description} changed while it was being copied.`);
        }
        if (copied !== openedBefore.size) {
            throw new Error(`${description} changed while it was being copied.`);
        }
        const digest = hasher.digest('hex');
        if (expectedHash && digest !== expectedHash) {
            throw new Error(`${description} changed after it was approved.`);
        }
        fs.closeSync(output);
        output = null;
        fs.closeSync(input);
        input = null;

        const published = fs.lstatSync(target, { bigint: true });
        if (!published.isFile() || published.isSymbolicLink() || published.nlink !== 1n || published.size !== copied) {
            throw new Error(`${description} could not be published safely.`);
        }
        return { size: copied, sha256: digest };
    } catch (error) {
        if (output !== null) {
            try { fs.closeSync(output); } catch {}
        }
        if (input !== null) {
            try { fs.closeSync(input); } catch {}
        }
        if (created) {
            try { fs.rmSync(target, { force: true }); } catch {}
        } else if (error?.code === 'EEXIST') {
            try {
                if (fs.lstatSync(target).isSymbolicLink()) fs.rmSync(target, { force: true });
            } catch {}
        }
        throw error;
    }
}



module.exports = {
    MAX_SCRIPT_RESOURCE_DEPTH,
    MAX_SCRIPT_RESOURCE_ENTRIES,
    MAX_SCRIPT_RESOURCE_PATH_BYTES,
    MAX_STAGED_ARTIFACT_BYTES,
    MAX_STAGED_TOTAL_BYTES,
    assertPatchFile,
    copyPatchFileExclusive,
    copyTreeSnapshot,
    inspectScriptResourceTree,
    patchOutputSize,
    sha256File,
    treeSha256,
    verifyPatchSourceHash
};
