import { rustStatements } from '../source.mjs';

// It knows the ways this project wrote it. A loop that skips the error by hand passes.
export default {
  forms: ['error-as-answer/incomplete-walk-taken-as-whole'],
  say: 'Keep the errors of the walk and tell the caller that it is incomplete. A walk that skipped a folder must not pass for the whole vault.',
  scan: rustStatements(/filter_map\(\s*(?:\|\w+\| \w+\.ok\(\)|Result::ok)\s*\)|(?:WalkDir::new|read_dir\()[^;]*\.flatten\(\)|if let Ok\(\w+\) = (?:std::)?fs::read_dir/),
};
