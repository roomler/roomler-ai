// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// Vue with its template compiler: the harness compiles the viewer's button out
// of its own template (`softkbd.ts`). The package types only its main entry.
declare module 'vue/dist/vue.esm-bundler.js' {
  export { compile } from 'vue'
}
