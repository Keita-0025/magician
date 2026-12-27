import { createHash } from 'node:crypto';
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import type { Plugin } from 'vite';
import { defineConfig } from 'vitest/config';
import { svelte } from '@sveltejs/vite-plugin-svelte';

function injectServiceWorkerManifest(): Plugin {
  let outDir = 'dist';
  return {
    name: 'magician-sw-manifest',
    apply: 'build',
    configResolved(config) {
      outDir = config.build.outDir;
    },
    closeBundle() {
      const distRoot = resolve(process.cwd(), outDir);
      const swPath = join(distRoot, 'sw.js');
      if (!existsSync(swPath)) return;

      const assetsDir = join(distRoot, 'assets');
      const assetFiles = existsSync(assetsDir)
        ? readdirSync(assetsDir)
            .filter((file) => !file.endsWith('.map'))
            .sort()
        : [];
      const assetPaths = assetFiles.map((file) => `/assets/${file}`);

      const hash = createHash('sha256');
      for (const file of assetFiles) {
        hash.update(file);
        hash.update(readFileSync(join(assetsDir, file)));
      }
      const buildHash = hash.digest('hex').slice(0, 10) || 'dev';

      const source = readFileSync(swPath, 'utf8');
      const updated = source
        .replace('__SW_BUILD_HASH__', buildHash)
        .replace('/*__SW_PRECACHE_ASSETS__*/ []', JSON.stringify(assetPaths));
      writeFileSync(swPath, updated, 'utf8');
    },
  };
}

export default defineConfig({
  plugins: [svelte(), injectServiceWorkerManifest()],
  esbuild: {
    legalComments: 'none',
  },
  build: {
    target: 'es2022',
    outDir: 'dist',
    sourcemap: false,
    minify: 'esbuild',
    cssMinify: true,
  },
  test: {
    environment: 'node',
    include: ['src/**/*.test.ts'],
  },
});
