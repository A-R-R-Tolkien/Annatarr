import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

export default defineConfig({
  plugins: [svelte()],
  build: {
    modulePreload: false,
    rollupOptions: {
      input: 'src/loader.ts',
      output: { entryFileNames: 'loader.js', chunkFileNames: '[name].js' },
    },
  },
});
