// Interim: issue #294 bans these calls in clippy.toml, which also sees aliases. Remove this rule there.
import { rustStatements } from '../source.mjs';

export default {
  forms: ['half-applied/write-in-place', 'platform/windows-transient-lock'],
  say: 'Use durable::replace(path, data, mode): it writes beside the file and swaps it in, so a crash leaves the old file or the new one.',
  scan: rustStatements(/\bfs::(?:write|copy)\(|\bFile::create\(/, (path) => path === 'src-tauri/src/durable.rs'),
};
