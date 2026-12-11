// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const os = require('os');
const path = require('path');
const { readJsonSync, writeJsonAtomicSync } = require('../node/storage/AtomicStore');

const temporaryDirectories = [];

afterEach(() => {
    while (temporaryDirectories.length) {
        fs.rmSync(temporaryDirectories.pop(), { recursive: true, force: true });
    }
});

describe('AtomicStore', () => {
    it('preserves hash markers inside JSON strings', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const file = path.join(root, 'store.json');
        fs.writeFileSync(file, JSON.stringify({ note: 'keep ## inside strings' }));

        expect(readJsonSync(file)).toEqual({ note: 'keep ## inside strings' });
    });

    it('accepts legacy suffixes only after a complete JSON value', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const file = path.join(root, 'store.json');
        fs.writeFileSync(file, '{"version":1} ## legacy suffix');
        expect(readJsonSync(file)).toEqual({ version: 1 });

        fs.writeFileSync(file, '{"version":1} unexpected');
        expect(() => readJsonSync(file)).toThrow();
    });

    it('does not read linked or hardlinked JSON stores', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const outside = path.join(root, 'outside.json');
        fs.writeFileSync(outside, '{"version":9}\n');

        if (process.platform !== 'win32') {
            const linked = path.join(root, 'linked.json');
            fs.symlinkSync(outside, linked);
            expect(readJsonSync(linked, { fallback: true })).toEqual({ fallback: true });
            expect(() => readJsonSync(linked)).toThrow(/not a regular file/);
        }

        const hardlinked = path.join(root, 'hardlinked.json');
        fs.linkSync(outside, hardlinked);
        expect(readJsonSync(hardlinked, { fallback: true })).toEqual({ fallback: true });
        expect(() => readJsonSync(hardlinked)).toThrow(/hardlink/);
    });

    it('rejects oversized JSON stores before reading them', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const file = path.join(root, 'oversized.json');
        const descriptor = fs.openSync(file, 'w');
        try {
            fs.ftruncateSync(descriptor, 16 * 1024 * 1024 + 1);
        } finally {
            fs.closeSync(descriptor);
        }

        expect(readJsonSync(file, { fallback: true })).toEqual({ fallback: true });
        expect(() => readJsonSync(file)).toThrow(/size limit/);
    });

    it('refuses to replace a linked store through the backup path', () => {
        if (process.platform === 'win32') return;
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const outside = path.join(root, 'outside.json');
        const file = path.join(root, 'store.json');
        fs.writeFileSync(outside, '{"outside":true}\n');
        fs.symlinkSync(outside, file);

        expect(() => writeJsonAtomicSync(file, { version: 2 })).toThrow(/linked store/);
        expect(fs.readFileSync(outside, 'utf8')).toBe('{"outside":true}\n');
        expect(fs.lstatSync(file).isSymbolicLink()).toBe(true);
    });

    it('replaces a linked backup path instead of writing through it', () => {
        if (process.platform === 'win32') return;
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const file = path.join(root, 'store.json');
        const outside = path.join(root, 'outside.json');

        writeJsonAtomicSync(file, { version: 1 });
        fs.writeFileSync(outside, '{"outside":true}\n');
        fs.symlinkSync(outside, `${file}.backup`);
        writeJsonAtomicSync(file, { version: 2 });

        expect(fs.readFileSync(outside, 'utf8')).toBe('{"outside":true}\n');
        expect(fs.lstatSync(`${file}.backup`).isSymbolicLink()).toBe(false);
        expect(readJsonSync(`${file}.backup`)).toEqual({ version: 1 });
        expect(readJsonSync(file)).toEqual({ version: 2 });
    });

    it('writes valid JSON and preserves a backup', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-store-test-'));
        temporaryDirectories.push(root);
        const file = path.join(root, 'store.json');

        writeJsonAtomicSync(file, { version: 1 });
        writeJsonAtomicSync(file, { version: 2 });

        expect(readJsonSync(file)).toEqual({ version: 2 });
        expect(readJsonSync(`${file}.backup`)).toEqual({ version: 1 });
    });
});
