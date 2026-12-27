import recommendedIncremental from 'eslint-config-agent/recommended-incremental'

export default [
  // dist and target are build output. wa-js.js is a vendored bundle.
  { ignores: ['dist/', 'target/', 'extension/wa-js.js'] },
  ...recommendedIncremental,
  // tsconfig.json does not include these files.
  {
    files: ['test/*.ts', '*.config.ts'],
    languageOptions: {
      parserOptions: { projectService: false, project: './tsconfig.eslint.json' },
    },
  },
]
