#!/usr/bin/env node

// npx compares only this package with the registry, so it never updates the program in its copy.
if (/[\\/]_npx[\\/]/.test(__dirname)) {
  console.error('contrib-scout: npx does not update this copy. For the newest version, run: npx @freesialuo/contrib-scout@latest');
}

// contrib-scout-program is an npm alias of @freesialuo/contrib-scout. Both packages bring the same command,
// and npm links the one that sorts first: under its own name that is the program, without the warning above.
// Its launcher starts the program only as the main module, so make it that.
process.argv[1] = require.resolve('contrib-scout-program/bin/contrib-scout.cjs');
require('node:module').runMain();
