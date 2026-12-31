import { defineConfig } from 'vite'
import { copyFileSync } from 'node:fs'

export default defineConfig({
  publicDir: false,
  build: {
    lib: {
      entry: 'src/carbon.ts',
      name: 'LumiCarbon',
      formats: ['iife'],
      fileName: () => 'carbon.js',
    },
    outDir: 'dist/runtime',
  },
  plugins: [
    {
      name: 'echarts',
      closeBundle() {
        copyFileSync('node_modules/echarts/dist/echarts.min.js', 'dist/runtime/echarts.js')
      },
    },
  ],
})
