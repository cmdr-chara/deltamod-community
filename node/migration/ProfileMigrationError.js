'use strict';

class ProfileMigrationError extends Error {
    constructor(code, message, details = {}) {
        super(message);
        this.name = 'ProfileMigrationError';
        this.code = code;
        this.details = details;
    }
}


module.exports = { ProfileMigrationError };
