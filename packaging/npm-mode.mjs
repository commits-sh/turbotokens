// Change only the optional platform map. The verifier, CI and publisher read it
// from the reviewed manifest, never a separate workflow input or environment.
import { writeFileSync } from 'node:fs';
import { pkg, targets, checkWrapper } from './npm-packages.mjs';

switch (process.argv[2]) {
  case 'platforms':
    pkg.optionalDependencies = Object.fromEntries(targets.map(t => [t.name, pkg.version]));
    break;
  case 'download':
    delete pkg.optionalDependencies;
    break;
  default:
    throw new Error('Usage: node packaging/npm-mode.mjs download|platforms');
}
checkWrapper(pkg);
writeFileSync(new URL('../npm/package.json', import.meta.url), JSON.stringify(pkg, null, 2) + '\n');
