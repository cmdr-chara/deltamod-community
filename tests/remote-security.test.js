// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const os = require('os');
const path = require('path');
const { describe, expect, it } = globalThis;
const {
    isApprovedGameBananaHost,
    downloadToFile,
    validateRemoteUrl
} = require('../node/security/RemoteSecurity');

describe('GameBanana remote URL validation', () => {
    it.each([
        'https://gamebanana.com/mmdl/123',
        'https://images.gamebanana.com/example.png',
        'https://files.gamebanana.com/archive.zip'
    ])('accepts approved URL %s', value => {
        expect(validateRemoteUrl(value).protocol).toBe('https:');
    });

    it.each([
        'http://gamebanana.com/mmdl/123',
        'https://gamebanana.com.evil.example/archive.zip',
        'https://127.0.0.1/archive.zip',
        'file:///etc/passwd'
    ])('rejects unsafe URL %s', value => {
        expect(() => validateRemoteUrl(value)).toThrow();
    });

    it('does not approve suffix lookalikes', () => {
        expect(isApprovedGameBananaHost('notgamebanana.com')).toBe(false);
    });
});

describe('downloadToFile', () => {
    it('does not delete a preexisting destination when exclusive creation fails', async () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-remote-test-'));
        try {
            const destination = path.join(root, 'download.bin');
            fs.writeFileSync(destination, 'keep me');
            const originalFetch = globalThis.fetch;
            globalThis.fetch = async () => new Response('replacement', { status: 200 });
            try {
                await expect(downloadToFile('https://files.gamebanana.com/archive.zip', destination))
                    .rejects.toMatchObject({ code: 'EEXIST' });
            } finally {
                globalThis.fetch = originalFetch;
            }
            expect(fs.readFileSync(destination, 'utf8')).toBe('keep me');
        } finally {
            fs.rmSync(root, { recursive: true, force: true });
        }
    });

    it('writes a successful download exclusively', async () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-remote-test-'));
        try {
            const destination = path.join(root, 'download.bin');
            const originalFetch = globalThis.fetch;
            globalThis.fetch = async () => new Response('downloaded', {
                status: 200,
                headers: { 'content-length': '10' }
            });
            try {
                const result = await downloadToFile('https://files.gamebanana.com/archive.zip', destination);
                expect(result.bytes).toBe(10);
            } finally {
                globalThis.fetch = originalFetch;
            }
            expect(fs.readFileSync(destination, 'utf8')).toBe('downloaded');
        } finally {
            fs.rmSync(root, { recursive: true, force: true });
        }
    });
});
