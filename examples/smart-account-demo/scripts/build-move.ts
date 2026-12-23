// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Compiles the password authenticator package and writes its bytecode where the demo reads it.
//!
//! Needs an `iota` CLI of the network's version. Set `IOTA_BIN` to use another binary.

import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const packageDir = fileURLToPath(new URL('../move/password_authenticator', import.meta.url));
const outFile = fileURLToPath(
    new URL('../src/lib/generated/password_authenticator.json', import.meta.url),
);

const output = execFileSync(
    process.env.IOTA_BIN ?? 'iota',
    ['move', 'build', '--dump-bytecode-as-base64', '--path', packageDir],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] },
);
const { modules, dependencies } = JSON.parse(output.slice(output.indexOf('{')));

mkdirSync(fileURLToPath(new URL('../src/lib/generated', import.meta.url)), { recursive: true });
writeFileSync(outFile, `${JSON.stringify({ modules, dependencies }, null, 4)}\n`);
console.log(`wrote ${outFile}`);
