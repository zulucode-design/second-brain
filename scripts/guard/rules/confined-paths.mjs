// Catches a command with a text or path parameter named like a path, when neither it nor a function it calls
// runs a helper that confines.
// Does not see a path under another name, such as `name`, `note` or `vault`, or inside a struct, a command that
// confines one path and not the other or does not heed the answer, or a helper that only sounds strict.
import { callFinder, lineAt, rustFunctions } from '../source.mjs';

// Two lists of names that must stay lists: most text parameters of commands hold no path, and what a
// helper proves cannot be read from its code.
const CONFINES = /^(?:ensure_\w*(?:path|dir|entry|destination|note|notebook|content|vault)\w*|safe_relative_path|validate\w*_path\w*|validated_\w+|vault_note_path|safe_child_name)$/;
const PATH_PARAMETER = /^(?!\w+_ids?\b)(\w*(?:path|dir|folder|file|parent|relative|notebook|source|destination)\w*|(?:\w+_)?(?:from|to|target|dest|src|location|root)):(?:Option<|Vec<|\w+::)*(?:String\b|PathBuf\b|&(?:'\w+ )?(?:str|Path)\b)/;

export default {
  reads: /\.rs$/,
  forms: ['security/path-not-confined'],
  say: 'Pass the path through a helper that proves it stays in the vault before you use it, such as ensure_note_path or safe_relative_path in vault/operations.rs.',
  scan(files) {
    const functions = rustFunctions(files);
    const callsOf = callFinder(functions);
    const calls = new Map(functions.map((fn) => [fn, callsOf(fn)]));
    const confined = new Set(functions.filter((fn) => calls.get(fn).some(({ name }) => CONFINES.test(name))));
    for (let size = -1; size !== confined.size; ) {
      size = confined.size;
      // Where a call could run one of several functions, all of them must confine.
      for (const fn of functions) if (calls.get(fn).some(({ targets }) => targets.length && !targets.elsewhere && targets.every((target) => confined.has(target)))) confined.add(fn);
    }
    return functions.flatMap((fn) => {
      const named = fn.parameters.map((parameter) => parameter.match(PATH_PARAMETER)?.[1]).filter(Boolean);
      if (!/#\[(?:tauri::)?command\b/.test(fn.attributes) || !named.length || confined.has(fn)) return [];
      return [{ path: fn.file.path, line: lineAt(fn.file.text, fn.file.from[fn.start]), at: fn.file.from[fn.body] + 1, key: 'unconfined', core: '', text: `the command ${fn.name} takes ${named.join(', ')} and never confines it` }];
    });
  },
};
