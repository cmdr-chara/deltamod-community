// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

const MAX_JSON_STORE_BYTES = 16 * 1024 * 1024;

function temporaryName(filePath) {
    return `${filePath}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`;
}

function writeFileAtomicSync(filePath, contents, options = {}) {
    const parent = path.dirname(filePath);
    fs.mkdirSync(parent, { recursive: true });

    const tempPath = temporaryName(filePath);
    const backupPath = `${filePath}.backup`;
    let descriptor;
    let backupTempPath = null;

    try {
        descriptor = fs.openSync(tempPath, 'wx', 0o600);
        fs.writeFileSync(descriptor, contents, options.encoding || 'utf8');
        fs.fsyncSync(descriptor);
        fs.closeSync(descriptor);
        descriptor = null;

        if (options.backup !== false && fs.existsSync(filePath)) {
            backupTempPath = temporaryName(backupPath);
            const sourceMode = fs.statSync(filePath).mode & 0o777;
            const backupDescriptor = fs.openSync(backupTempPath, 'wx', sourceMode);
            try {
                fs.writeFileSync(backupDescriptor, fs.readFileSync(filePath));
                fs.fsyncSync(backupDescriptor);
            } finally {
                fs.closeSync(backupDescriptor);
            }
            fs.renameSync(backupTempPath, backupPath);
            backupTempPath = null;
        }

        fs.renameSync(tempPath, filePath);
        if (process.platform !== 'win32') {
            const directoryDescriptor = fs.openSync(parent, 'r');
            try {
                fs.fsyncSync(directoryDescriptor);
            } finally {
                fs.closeSync(directoryDescriptor);
            }
        }
        return filePath;
    } catch (error) {
        if (descriptor !== undefined && descriptor !== null) {
            try { fs.closeSync(descriptor); } catch {}
        }
        try { fs.rmSync(tempPath, { force: true }); } catch {}
        if (backupTempPath) {
            try { fs.rmSync(backupTempPath, { force: true }); } catch {}
        }
        throw error;
    }
}

function writeJsonAtomicSync(filePath, value, options = {}) {
    const serialized = `${JSON.stringify(value, null, options.spaces ?? 2)}\n`;
    return writeFileAtomicSync(filePath, serialized, options);
}

function firstJsonValueEnd(text) {
    let index = 0;
    while (index < text.length && /\s/.test(text[index])) index += 1;
    if (index >= text.length) throw new SyntaxError('JSON store is empty.');

    if (text[index] === '"') {
        index += 1;
        while (index < text.length) {
            if (text[index] === '\\') index += 2;
            else if (text[index] === '"') return index + 1;
            else index += 1;
        }
        throw new SyntaxError('JSON string is unterminated.');
    }

    if (text[index] === '{' || text[index] === '[') {
        let depth = 0;
        let inString = false;
        for (; index < text.length; index += 1) {
            const character = text[index];
            if (inString) {
                if (character === '\\') index += 1;
                else if (character === '"') inString = false;
                continue;
            }
            if (character === '"') inString = true;
            else if (character === '{' || character === '[') depth += 1;
            else if (character === '}' || character === ']') {
                depth -= 1;
                if (depth === 0) return index + 1;
                if (depth < 0) break;
            }
        }
        throw new SyntaxError('JSON value is unterminated.');
    }

    const primitiveEnd = text.slice(index).search(/[\s,}\]#]/);
    return primitiveEnd === -1 ? text.length : index + primitiveEnd;
}

function parseLegacyJson(text) {
    const end = firstJsonValueEnd(text);
    const value = JSON.parse(text.slice(0, end));
    const suffix = text.slice(end).trimStart();
    if (suffix && !suffix.startsWith('##')) {
        throw new SyntaxError('JSON store contains unexpected trailing data.');
    }
    return value;
}

function validateJsonStoreStats(stats, filePath) {
    if (!stats.isFile() || stats.isSymbolicLink()) {
        throw new Error(`JSON store is not a regular file: ${filePath}`);
    }
    if (stats.nlink !== 1n) {
        throw new Error(`JSON store is a hardlink: ${filePath}`);
    }
    if (stats.size > BigInt(MAX_JSON_STORE_BYTES)) {
        throw new Error(`JSON store exceeds the size limit: ${filePath}`);
    }
}

function jsonStoreStatsChanged(before, after) {
    return before.dev !== after.dev
        || before.ino !== after.ino
        || before.nlink !== after.nlink
        || before.size !== after.size
        || before.mtimeMs !== after.mtimeMs;
}

function readJsonStoreFile(filePath) {
    const pathBefore = fs.lstatSync(filePath, { bigint: true });
    validateJsonStoreStats(pathBefore, filePath);
    const descriptor = fs.openSync(filePath, 'r');
    try {
        const openedBefore = fs.fstatSync(descriptor, { bigint: true });
        validateJsonStoreStats(openedBefore, filePath);
        if (jsonStoreStatsChanged(pathBefore, openedBefore)) {
            throw new Error(`JSON store changed before it could be read: ${filePath}`);
        }
        const buffer = Buffer.alloc(MAX_JSON_STORE_BYTES + 1);
        let bytesRead = 0;
        while (bytesRead < buffer.length) {
            const amount = fs.readSync(descriptor, buffer, bytesRead, buffer.length - bytesRead, bytesRead);
            if (amount === 0) break;
            bytesRead += amount;
        }
        const openedAfter = fs.fstatSync(descriptor, { bigint: true });
        const pathAfter = fs.lstatSync(filePath, { bigint: true });
        validateJsonStoreStats(openedAfter, filePath);
        validateJsonStoreStats(pathAfter, filePath);
        if (jsonStoreStatsChanged(openedBefore, openedAfter)
            || jsonStoreStatsChanged(openedAfter, pathAfter)) {
            throw new Error(`JSON store changed while it was being read: ${filePath}`);
        }
        if (bytesRead > MAX_JSON_STORE_BYTES) {
            throw new Error(`JSON store exceeds the size limit: ${filePath}`);
        }
        return buffer.toString('utf8', 0, bytesRead);
    } finally {
        fs.closeSync(descriptor);
    }
}

function readJsonSync(filePath, fallback = null) {
    try {
        return parseLegacyJson(readJsonStoreFile(filePath));
    } catch (error) {
        if (arguments.length >= 2) return fallback;
        error.code = error.code || 'INVALID_JSON_STORE';
        throw error;
    }
}

module.exports = {
    writeFileAtomicSync,
    writeJsonAtomicSync,
    readJsonSync,
    parseLegacyJson
};
