export const releases = {
  '7.0.2': {
    repo: 'typescript-go',
    tag: 'typescript/v7.0.2',
    commit: '2bd066d87f5bafd315be9f40889d0a60b9e58e0b',
    integrity:
      'sha512-8FYau96o3NKOhbjKi/qNvG/W5jhzxkbdm5sj9AbZ/5T5sWqn3hJgLfGx27sRKZWTvyzCP8dLRBTf5tBTSRVUNA==',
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
    integrity:
      'sha512-cdQgy9zeZD9/O33DgeCRmRCC2Krndfwy28I/iE3smiIe94nXIxVHOHTWDa/uVFOXVjsUlc6IWAgtn7cGAVIEog==',
    dir: 'tsc',
    cmd: 'tsc',
    embedEntries: 2,
    libMap: 'declarations_generated.go',
    defaultLib: ', isDefaultLib: true',
  },
};
