import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vite';

export default defineConfig({
  root: fileURLToPath(new URL('.', import.meta.url)),
  base: './',
  esbuild: { jsx: 'automatic' },
  build: {
    // Keep xterm's mode-query handler intact in the packaged WebKit view.
    minify: false,
    outDir: fileURLToPath(new URL('../frontend-dist/', import.meta.url)),
    emptyOutDir: true,
  },
});
