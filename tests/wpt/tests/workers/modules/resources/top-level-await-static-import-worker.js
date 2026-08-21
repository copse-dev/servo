import {value} from './top-level-await-static-import.js';

await Promise.resolve();
postMessage(value);
