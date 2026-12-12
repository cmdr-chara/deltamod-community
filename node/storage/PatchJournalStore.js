const fs = require('fs');
const path = require('path');
const { readJsonSync } = require('./AtomicStore');

const JOURNAL_NAME = '.deltamod-community-patch-journal.json';
const BACKUP_DIRECTORY_NAME = '.deltamod-community-patch-backups';

function journalObjectExists(filePath) {
    return lstatOrNull(filePath) !== null;
}

function journalPrimaryPath(gamePath) {
    return path.join(gamePath, JOURNAL_NAME);
}

function syncParentDirectorySync(filePath) {
    if (process.platform === 'win32') return;
    const descriptor = fs.openSync(path.dirname(filePath), 'r');
    try {
        fs.fsyncSync(descriptor);
    } finally {
        fs.closeSync(descriptor);
    }
}

function regularJournalFile(filePath) {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile() || stat.isSymbolicLink() || (process.platform !== 'win32' && stat.nlink !== 1)) {
        throw new Error('The patch recovery journal is invalid; no game files were changed.');
    }
}

function writeJournalSync(filePath, journal) {
    const bytes = `${JSON.stringify(journal, null, 2)}\n`;
    const temporary = `${filePath}.tmp`;
    const backup = `${filePath}.bak`;
    fs.mkdirSync(path.dirname(filePath), { recursive: true });

    let descriptor = fs.openSync(temporary, 'wx', 0o600);
    try {
        fs.writeFileSync(descriptor, bytes, 'utf8');
        fs.fsyncSync(descriptor);
    } finally {
        fs.closeSync(descriptor);
    }

    if (!journalObjectExists(filePath) && journalObjectExists(backup)) {
        regularJournalFile(backup);
        fs.renameSync(backup, filePath);
        syncParentDirectorySync(filePath);
    }

    if (!journalObjectExists(filePath)) {
        fs.renameSync(temporary, filePath);
        try {
            syncParentDirectorySync(filePath);
        } catch (error) {
            fs.rmSync(filePath, { force: true });
            fs.rmSync(temporary, { force: true });
            throw error;
        }
        return;
    }

    regularJournalFile(filePath);
    fs.rmSync(backup, { force: true });
    fs.renameSync(filePath, backup);
    try {
        syncParentDirectorySync(filePath);
    } catch (error) {
        try { fs.renameSync(backup, filePath); } catch {}
        fs.rmSync(temporary, { force: true });
        throw error;
    }
    try {
        fs.renameSync(temporary, filePath);
    } catch (error) {
        try { fs.renameSync(backup, filePath); } catch {}
        fs.rmSync(temporary, { force: true });
        throw error;
    }

    try {
        syncParentDirectorySync(filePath);
        fs.rmSync(backup, { force: true });
        syncParentDirectorySync(filePath);
    } catch {}
}

function loadJournal(gamePath) {
    const filePath = journalPrimaryPath(gamePath);
    const backup = `${filePath}.bak`;
    if (!journalObjectExists(filePath)) {
        if (!journalObjectExists(backup)) return undefined;
        regularJournalFile(backup);
        fs.renameSync(backup, filePath);
        syncParentDirectorySync(filePath);
    }
    regularJournalFile(filePath);
    const journal = readJsonSync(filePath);
    if (journalObjectExists(backup)) {
        fs.rmSync(backup, { force: true });
        try { syncParentDirectorySync(filePath); } catch {}
    }
    return journal;
}

function writeJournal(gamePath, journal) {
    writeJournalSync(journalPrimaryPath(gamePath), journal);
}

function lstatOrNull(filePath) {
    try {
        return fs.lstatSync(filePath);
    } catch (error) {
        if (error.code === 'ENOENT') return null;
        throw error;
    }
}

module.exports = {
    BACKUP_DIRECTORY_NAME,
    JOURNAL_NAME,
    loadJournal,
    lstatOrNull,
    syncParentDirectorySync,
    writeJournal
};
