// Catches a `setContent` whose options do not name `emitUpdate`, and a `setEditable` without its second
// argument, in src/. Options kept under a name count as not said.
// Does not see another call of the editor that reports an edit, or a call under another name.
import { closing, isScript, lineAt, mask, splitArguments, squeeze } from '../source.mjs';

export default {
  forms: ['library-assumption/api-default-unread', 'race/own-change-seen-as-foreign', 'two-decoders/second-way-into-the-editor'],
  say: 'Use loadContent() from src/lib/utils/editor-updates.ts, or say whether it counts as an edit: `setContent(html, { emitUpdate: false })`, `setEditable(value, false)`. The default reports an edit nobody made.',
  scan: (files) => [...files].filter(([path]) => path.startsWith('src/') && isScript(path)).flatMap(([path, text]) => {
    const code = mask(path, text);
    return [...code.matchAll(/\.\s*(setContent|setEditable)\s*(?:\?\.\s*)?\(/g)].flatMap((match) => {
      const end = closing(code, match.index + match[0].length - 1);
      const said = (splitArguments(code.slice(match.index + match[0].length, end - 1))[1] ?? '').trim();
      const options = /^\{[^]*\}$/.test(said) ? splitArguments(said.slice(1, -1)) : [];
      if (match[1] === 'setContent' ? options.some((option) => /^\s*emitUpdate\s*(?:$|:\s*(?!undefined\s*$)\S)/.test(option)) : !['', 'undefined'].includes(said)) return [];
      const shown = squeeze(text.slice(match.index + 1, end));
      return [{ path, line: lineAt(text, match.index), at: match.index, key: shown, core: match[1], text: shown }];
    });
  }),
};
