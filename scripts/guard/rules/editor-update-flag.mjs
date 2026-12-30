// Catches in src/ a `setContent` whose options do not end in an own `emitUpdate: true` or `false`, a `setEditable`
// whose second argument is not `true` or `false`, and a `clearContent` whose first is not. A value kept under a
// name counts as not said.
// Does not see another call of the editor that reports an edit, or a call under another name.
import { closing, hitAt, scriptFiles, splitArguments } from '../source.mjs';

/** Whether the last property that can set the flag sets it: a spread, a computed or a quoted name may too. */
const says = (options) => /^\{.*\}$/.test(options)
  && /^emitUpdate:(?:true|false)$/.test(splitArguments(options.slice(1, -1)).findLast((option) => /^(?:\.\.\.|[['"`]|(?:get |set )?emitUpdate\b)/.test(option)));

export default {
  forms: ['library-assumption/api-default-unread', 'race/own-change-seen-as-foreign', 'two-decoders/second-way-into-the-editor'],
  say: 'Use loadContent() from src/lib/utils/editor-updates.ts, or say whether it counts as an edit: `setContent(html, { emitUpdate: false })`, `setEditable(value, false)`. The default reports an edit nobody made.',
  scan: (files) => scriptFiles(files, /^src\//).flatMap((file) => [...file.code.matchAll(/(?<![\w$]|\bfunction )(setContent|setEditable|clearContent)\(/g)].flatMap((match) => {
    const end = closing(file.code, match.index + match[0].length - 1);
    const said = splitArguments(file.code.slice(match.index + match[0].length, end - 1))[match[1] === 'clearContent' ? 0 : 1] ?? '';
    return (match[1] === 'setContent' ? says(said) : /^(?:true|false)$/.test(said)) ? [] : [hitAt(file, match.index, end, { core: match[1] })];
  })),
};
