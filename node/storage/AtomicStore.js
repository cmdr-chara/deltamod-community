// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

function temporaryName(filePath) {
    return `${filePath}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`;
}

function writeFileAtomicSync(filePath, contents, options = {}) {
    const parent = path.dirname(filePath);
    fs.mkdirSync(parent, { recursive: true });

    const tempPath = temporaryName(filePath);
    const backupPath = `${filePath}.backup`;
    let descriptor;

    try {
        descriptor = fs.openSync(tempPath, 'wx', 0o600);
        fs.writeFileSync(descriptor, contents, options.encoding || 'utf8');
        fs.fsyncSync(descriptor);
        fs.closeSync(descriptor);
        descriptor = null;

        if (options.backup !== false && fs.existsSync(filePath)) {
            fs.copyFileSync(filePath, backupPath);
        }

        fs.renameSync(tempPath, filePath);
        return filePath;
    } catch (error) {
        if (descriptor !== undefined && descriptor !== null) {
            try { fs.closeSync(descriptor); } catch {}
        }
        try { fs.rmSync(tempPath, { force: true }); } catch {}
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

function readJsonSync(filePath, fallback = null) {
    try {
        return parseLegacyJson(fs.readFileSync(filePath, 'utf8'));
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
