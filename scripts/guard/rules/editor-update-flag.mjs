import { closing, isScript, lineAt, mask, splitArguments, squeeze } from '../source.mjs';

// It knows the editor's two calls that report an edit by default. A third one would have to be added.
export default {
  forms: ['library-assumption/api-default-unread', 'race/own-change-seen-as-foreign', 'two-decoders/second-way-into-the-editor'],
  say: 'Use loadContent() from src/lib/utils/editor-updates.ts, or say whether it counts as an edit: `setContent(html, { emitUpdate: false })`, `setEditable(value, false)`. The default reports an edit nobody made.',
  scan: (files) => [...files].filter(([path]) => path.startsWith('src/') && isScript(path)).flatMap(([path, text]) => {
    const code = mask(path, text);
    return [...code.matchAll(/\.(setContent|setEditable)(?:\?\.)?\(/g)].flatMap((match) => {
      const end = closing(code, match.index + match[0].length - 1);
      const said = splitArguments(code.slice(match.index + match[0].length, end - 1)).slice(1).join();
      if (match[1] === 'setContent' ? /\bemitUpdate\b/.test(said) : said.trim()) return [];
      const shown = squeeze(text.slice(match.index + 1, end));
      return [{ path, line: lineAt(text, match.index), at: match.index, key: shown, core: match[1], text: shown }];
    });
  }),
};
