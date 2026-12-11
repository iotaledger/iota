// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

import { grpcRelay } from './server/grpc-relay.js';

export default defineConfig({
    plugins: [react(), grpcRelay()],
    // The README names this port, so the server fails rather than move to another one.
    server: { port: 5199, strictPort: true },
});
