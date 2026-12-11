const fs = require('fs');
const path = require('path');

const SHELL_SOURCE_FILES = [
    'modules/shell-theme.js',
    'modules/shell-pages.js',
    'modules/shell-ui.js',
    'modules/shell-navigation.js',
    'index.js'
];

function readShellSource(projectRoot) {
    return SHELL_SOURCE_FILES
        .map(file => fs.readFileSync(path.join(projectRoot, 'web', file), 'utf8'))
        .join('');
}

module.exports = { readShellSource, SHELL_SOURCE_FILES };
