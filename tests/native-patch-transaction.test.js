const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');

const roots = [];

afterEach(() => { while (roots.length) fs.rmSync(roots.pop(), { recursive: true, force: true }); });

function binary() {
    return path.join(__dirname, '..', 'native', 'target', 'debug', process.platform === 'win32'
        ? 'deltamod-patch-transaction-worker.exe' : 'deltamod-patch-transaction-worker');
}

function fixture() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-transaction-'));
    roots.push(root);
    const game = path.join(root, 'game');
    fs.mkdirSync(path.join(game, 'data'), { recursive: true });
    fs.writeFileSync(path.join(game, 'data', 'target.txt'), 'original');
    return { root, game };
}

function run(request) {
    const result = spawnSync(binary(), [], { input: `${JSON.stringify(request)}\n`, encoding: 'utf8', windowsHide: true, shell: false });
    expect(result.status).toBe(0);
    expect(result.stderr).toBe('');
    return JSON.parse(result.stdout);
}

function journal(transactionId = '123-456', operations = []) {
    return { schemaVersion: 1, transactionId: transactionId, state: 'patching', operations };
}

describe('native patch transaction worker', () => {
    it('durably backs up and reverse-restores a target', () => {
        const data = fixture();
        expect(run({ action: 'backup', game_root: data.game, journal: journal(), target: 'data/target.txt' })).toEqual({ ok: true });
        const saved = JSON.parse(fs.readFileSync(path.join(data.game, '.deltamod-community-patch-journal.json')));
        expect(saved.operations).toEqual([{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]);
        expect(saved).not.toHaveProperty('startedAt');
        expect(saved).not.toHaveProperty('completedAt');
        fs.writeFileSync(path.join(data.game, 'data', 'target.txt'), 'patched');
        expect(run({ action: 'restore', game_root: data.game, journal: saved })).toEqual({ ok: true });
        expect(fs.readFileSync(path.join(data.game, 'data', 'target.txt'), 'utf8')).toBe('original');
        expect(fs.existsSync(path.join(data.game, '.deltamod-community-patch-journal.json'))).toBe(false);
        expect(fs.existsSync(path.join(data.game, '.deltamod-community-patch-backups'))).toBe(false);
    });

    it('creates missing target parents for new backup targets', () => {
        const data = fixture();
        expect(run({ action: 'backup', game_root: data.game, journal: journal(), target: 'data/nested/created.txt' })).toEqual({ ok: true });
        expect(fs.statSync(path.join(data.game, 'data', 'nested')).isDirectory()).toBe(true);
        const saved = JSON.parse(fs.readFileSync(path.join(data.game, '.deltamod-community-patch-journal.json')));
        expect(saved.operations).toEqual([{ type: 'remove', target: 'data/nested/created.txt', state: 'applied' }]);
    });

    it('normalizes encoded backup targets before journaling and restore', () => {
        const data = fixture();
        expect(run({ action: 'backup', game_root: data.game, journal: journal(), target: 'data%2ftarget.txt' })).toEqual({ ok: true });
        const saved = JSON.parse(fs.readFileSync(path.join(data.game, '.deltamod-community-patch-journal.json')));
        expect(saved.operations).toEqual([{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]);
        expect(fs.existsSync(path.join(data.game, 'data%2ftarget.txt'))).toBe(false);
        expect(fs.existsSync(path.join(data.game, 'data', 'target.txt'))).toBe(false);
        fs.writeFileSync(path.join(data.game, 'data', 'target.txt'), 'patched');
        expect(run({ action: 'restore', game_root: data.game, journal: saved })).toEqual({ ok: true });
        expect(fs.readFileSync(path.join(data.game, 'data', 'target.txt'), 'utf8')).toBe('original');
    });

    it('omits backup for remove operations and recovers the legacy null shape', () => {
        const data = fixture();
        const target = path.join(data.game, 'data', 'created.txt');
        expect(run({ action: 'backup', game_root: data.game, journal: journal(), target: 'data/created.txt' })).toEqual({ ok: true });
        const saved = JSON.parse(fs.readFileSync(path.join(data.game, '.deltamod-community-patch-journal.json')));
        expect(saved.operations).toEqual([{ type: 'remove', target: 'data/created.txt', state: 'applied' }]);
        expect(Object.hasOwn(saved.operations[0], 'backup')).toBe(false);

        fs.writeFileSync(target, 'patched');
        const legacy = { ...saved, operations: [{ ...saved.operations[0], backup: null }] };
        expect(run({ action: 'restore', game_root: data.game, journal: legacy })).toEqual({ ok: true });
        expect(fs.existsSync(target)).toBe(false);
    });

    it('rejects linked journal files instead of promoting or replacing them', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const outside = path.join(data.root, 'outside.json');
        fs.writeFileSync(outside, 'outside');
        const journalPath = path.join(data.game, '.deltamod-community-patch-journal.json');
        fs.symlinkSync(outside, `${journalPath}.bak`);
        const response = run({ action: 'backup', game_root: data.game, journal: journal(), target: 'data/target.txt' });
        expect(response).toMatchObject({ ok: false, code: 'PATCH_TRANSACTION_INVALID' });
        expect(fs.lstatSync(`${journalPath}.bak`).isSymbolicLink()).toBe(true);
        expect(fs.existsSync(journalPath)).toBe(false);
        expect(fs.readFileSync(outside, 'utf8')).toBe('outside');
    });

    it('rejects transaction ids without digits on both sides', () => {
        const data = fixture();
        for (const transactionId of ['-', '1-', '-1', '1--1']) {
            const response = run({ action: 'restore', game_root: data.game, journal: journal(transactionId, []) });
            expect(response).toMatchObject({ ok: false, code: 'PATCH_TRANSACTION_INVALID' });
        }
    });

    it('rejects malformed and escaping journals without mutating the target', () => {
        const data = fixture();
        const response = run({ action: 'restore', game_root: data.game, journal: journal('../../escape', [{ type: 'remove', target: '../outside', state: 'applied' }]) });
        expect(response).toMatchObject({ ok: false, code: 'PATCH_TRANSACTION_INVALID' });
        expect(fs.readFileSync(path.join(data.game, 'data', 'target.txt'), 'utf8')).toBe('original');
    });

    it('rejects deep symlinked ancestors that escape the game root', () => {
        if (process.platform === 'win32') return;
        const data = fixture();
        const outside = path.join(data.root, 'outside');
        fs.mkdirSync(path.join(outside, 'nested'), { recursive: true });
        fs.symlinkSync(outside, path.join(data.game, 'linked'), 'dir');
        const operation = { type: 'restore', target: 'linked/nested/target.txt', backup: 'linked/nested/target.txt', state: 'pending' };
        const response = run({ action: 'restore', game_root: data.game, journal: journal('123-456', [operation]) });
        expect(response).toMatchObject({ ok: false, code: 'PATCH_TRANSACTION_INVALID' });
    });

    it('rejects encoded and backslash traversal in journal paths', () => {
        const data = fixture();
        for (const target of ['data\\..\\outside', '%252e%252e%252foutside']) {
            const response = run({
                action: 'restore',
                game_root: data.game,
                journal: journal('123-456', [{ type: 'remove', target, state: 'applied' }])
            });
            expect(response).toMatchObject({ ok: false, code: 'PATCH_TRANSACTION_INVALID' });
        }
        expect(fs.readFileSync(path.join(data.game, 'data', 'target.txt'), 'utf8')).toBe('original');
    });

    it('fails closed when an applied backup is missing', () => {
        const data = fixture();
        const response = run({ action: 'restore', game_root: data.game, journal: journal('123-456', [{ type: 'restore', target: 'data/target.txt', backup: 'data/target.txt', state: 'applied' }]) });
        expect(response).toMatchObject({ ok: false, code: 'PATCH_TRANSACTION_INVALID' });
        expect(fs.readFileSync(path.join(data.game, 'data', 'target.txt'), 'utf8')).toBe('original');
    });
});
