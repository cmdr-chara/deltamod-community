// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const {
    TARGETS,
    targetForCurrentPlatform,
    validateProvenance
} = require('../scripts/lib/g3mtool-provenance');
const {
    patcherPathFor,
    verifyG3MToolExecutable,
    G3MTOOL_EXECUTABLE_SHA256
} = require('../node/GamePatching');
const {
    assertDownloadUrl,
    validateArchiveEntries
} = require('../scripts/acquire-g3mtool');

const root = path.resolve(__dirname, '..');
const packageJson = require('../package.json');
const manifest = JSON.parse(fs.readFileSync(
    path.join(root, 'tools', 'G3MTool.provenance.json'),
    'utf8'
));

describe('G3MTool provenance', () => {
    it('pins the approved source, release, artifact sizes, and checksums', () => {
        expect(validateProvenance(structuredClone(manifest))).toEqual(manifest);
        expect(Object.keys(TARGETS)).toEqual([
            'win32-x64',
            'linux-x64',
            'darwin-x64',
            'darwin-arm64'
        ]);
    });

    it('maps both macOS architectures to their native patchers', () => {
        expect(patcherPathFor('darwin', 'x64')).toMatch(/[\\/]mac-x64[\\/]G3MTool$/);
        expect(patcherPathFor('darwin', 'arm64')).toMatch(/[\\/]mac-arm64[\\/]G3MTool$/);
        expect(() => patcherPathFor('darwin', 'ia32')).toThrow(/not packaged/i);
        expect(targetForCurrentPlatform()).toBe(`${process.platform}-${process.arch}`);
    });

    it('packages native macOS apps and DMGs without disabling updater signing', () => {
        const config = JSON.parse(fs.readFileSync(path.join(root, 'src-tauri', 'tauri.macos.conf.json')));
        expect(packageJson.scripts['build:tauri']).toContain('scripts/tauri-command.js build');
        expect(config.bundle.targets).toEqual(['app', 'dmg']);
        expect(config.bundle.createUpdaterArtifacts).toBe(true);
        expect(packageJson.build).toBeUndefined();
    });


    it('keeps runtime executable checksums synchronized with provenance', () => {
        for (const [target, artifact] of Object.entries(manifest.artifacts)) {
            expect(G3MTOOL_EXECUTABLE_SHA256[target]).toBe(artifact.executableSha256);
        }
        const current = `${process.platform}-${process.arch}`;
        if (G3MTOOL_EXECUTABLE_SHA256[current]) {
            expect(() => verifyG3MToolExecutable(patcherPathFor())).not.toThrow();
        }
    });

    it('rejects an unapproved source or incomplete checksum', () => {
        const unsafe = structuredClone(manifest);
        unsafe.sourceUrl = 'https://example.com/G3MTool';
        expect(() => validateProvenance(unsafe)).toThrow(/approved upstream/i);

        const incomplete = structuredClone(manifest);
        incomplete.artifacts['win32-x64'].archiveSha256 = 'abc';
        expect(() => validateProvenance(incomplete)).toThrow(/SHA-256/i);
    });

    it('allows only approved HTTPS download hosts', () => {
        expect(assertDownloadUrl(manifest.artifacts['win32-x64'].archiveUrl).hostname).toBe('github.com');
        expect(() => assertDownloadUrl('http://github.com/file.zip')).toThrow(/unapproved/i);
        expect(() => assertDownloadUrl('https://example.com/file.zip')).toThrow(/unapproved/i);
    });

    it('rejects traversal and unexpected archive entries', () => {
        const artifact = manifest.artifacts['win32-x64'];
        expect(() => validateArchiveEntries([
            { name: 'G3MTool.exe', attr: '....A' },
            { name: 'licenses/GPL-3.0.txt', attr: '....A' },
            { name: 'THIRD_PARTY_NOTICES.md', attr: '....A' }
        ], artifact)).not.toThrow();
        expect(() => validateArchiveEntries([
            { name: '../G3MTool.exe', attr: '....A' }
        ], artifact)).toThrow(/unsafe/i);
        expect(() => validateArchiveEntries([
            { name: 'unexpected.dll', attr: '....A' }
        ], artifact)).toThrow(/unexpected/i);
    });
});
