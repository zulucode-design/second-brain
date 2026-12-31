// Catches reqwest's `Client` and `ClientBuilder` made outside tls.rs, and `reqwest::get`.
// Does not see a client that a derived `Default` makes or a builder under a name falls back to, a TLS setup made by
// hand, or another library.
import { rustStatements } from '../source.mjs';

export default {
  forms: ['library-assumption/raw-http-client', 'input-validation/wait-without-end', 'security/unsafe-fetch'],
  say: 'Build the client in tls.rs, which installs the crypto provider and says why a build failed: local_client_builder() or local_blocking_client_builder().',
  scan: rustStatements(/(?<!\w)Client(?:Builder)?::(?:new|builder|default)\b|\bClient(?:Builder)?=Default::default\(|\breqwest::(?:blocking::)?get\(/, (path) => path === 'src-tauri/src/tls.rs'),
};
