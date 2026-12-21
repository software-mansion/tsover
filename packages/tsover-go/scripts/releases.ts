export const releases = {
  '7.0.2': {
    repo: 'typescript-go',
    tag: 'typescript/v7.0.2',
    commit: '2bd066d87f5bafd315be9f40889d0a60b9e58e0b',
    dir: '.',
    cmd: 'tsgo',
    embedEntries: 3,
    libMap: 'enummaps.go',
    defaultLib: '',
  },
  '7.1.2': {
    repo: 'TypeScript',
    tag: 'v7.1.2',
    commit: '715a8bf8d11b6ffac48be74167ea8caefa09e7a7',
    dir: 'tsc',
    cmd: 'tsc',
    embedEntries: 2,
    libMap: 'declarations_generated.go',
    defaultLib: ', isDefaultLib: true',
  },
};
