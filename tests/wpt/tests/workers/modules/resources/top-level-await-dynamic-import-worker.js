const {value} = await import('./top-level-await-dynamic-import.js');
postMessage(value);
