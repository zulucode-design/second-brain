import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const helper = fileURLToPath(new URL('../scripts/linux-test-package.sh', import.meta.url));
const rpmbuild = spawnSync('rpmbuild', ['--version']).status === 0;
// The helper is a Linux script, and the tests that run it directly assume Linux: the
// /var/tmp staging path, runuser, and a script path bash must read. So a Windows machine
// with Git Bash on its PATH skips them too, and bash is probed only on Linux.
const linux = process.platform === 'linux';
const bash = linux && spawnSync('bash', ['--version']).status === 0;
const helperSkip = !linux ? `the test package helper is Linux-only, and this platform is ${process.platform}` : !bash && 'bash not available';

// Builds a one-file package shaped like a Second Brain build, changed by the options.
function buildRpm(topdir, label, { name = 'second-brain', arch = 'x86_64', preamble = '', files = '/usr/bin/second-brain', install = '', sections = '' } = {}) {
  const spec = join(topdir, `${label}.spec`);
  writeFileSync(spec, `Name: ${name}
Version: 1
Release: 1
Summary: test
License: MIT
BuildArch: ${arch}
${preamble}
%global debug_package %{nil}
%global __os_install_post %{nil}
%description
test
%install
mkdir -p %{buildroot}/usr/bin
echo app > %{buildroot}/usr/bin/second-brain
${install}
%files
${files}
${sections}
`);
  const out = join(topdir, label);
  mkdirSync(out);
  const built = spawnSync('rpmbuild', ['-bb', '--quiet', '--define', `_topdir ${topdir}`, '--define', `_rpmdir ${out}`, spec], { encoding: 'utf8' });
  assert.equal(built.status, 0, built.stderr);
  const [archDir] = readdirSync(out);
  const [rpm] = readdirSync(join(out, archDir));
  return join(out, archDir, rpm);
}

function check(rpm) {
  return spawnSync('bash', ['-c', 'source "$1" && { check_candidate "$2" || exit 1; }', 'check', helper, rpm], { encoding: 'utf8' });
}

test('the test package helper installs only a plain Second Brain package', { skip: !rpmbuild && 'rpmbuild not installed' }, () => {
  const topdir = mkdtempSync(join(tmpdir(), 'sb-test-package-'));
  try {
    const good = buildRpm(topdir, 'good', {
      install: 'mkdir -p %{buildroot}/usr/share/icons/hicolor/256x256@2/apps\necho png > %{buildroot}/usr/share/icons/hicolor/256x256@2/apps/second-brain.png',
      files: '/usr/bin/second-brain\n/usr/share/icons/hicolor/256x256@2/apps/second-brain.png',
    });
    const accepted = check(good);
    assert.equal(accepted.status, 0, accepted.stderr);

    const rejected = {
      name: [{ name: 'second-brain-other' }, /not a second-brain x86_64 package/],
      arch: [{ arch: 'noarch' }, /not a second-brain x86_64 package/],
      post: [{ sections: '%post\ntrue' }, /scriptlets or triggers/],
      luaPretrans: [{ sections: '%pretrans -p <lua>\nprint("x")' }, /scriptlets or triggers/],
      fileTrigger: [{ sections: '%filetriggerin -- /usr/lib\ntrue' }, /scriptlets or triggers/],
      obsoletes: [{ preamble: 'Obsoletes: sudo' }, /obsoletes other packages/],
      sysusers: [{ preamble: '%add_sysuser m nobody wheel' }, /creates users or groups/],
      etc: [{ install: 'mkdir -p %{buildroot}/etc/sudoers.d\necho x > %{buildroot}/etc/sudoers.d/x', files: '/usr/bin/second-brain\n/etc/sudoers.d/x' }, /outside the Second Brain paths/],
      setuid: [{ files: '%attr(4755,root,root) /usr/bin/second-brain' }, /not a plain root-owned file/],
      owner: [{ files: '%attr(0755,nobody,nobody) /usr/bin/second-brain' }, /not a plain root-owned file/],
      caps: [{ files: '%caps(cap_net_raw=ep) /usr/bin/second-brain' }, /not a plain root-owned file/],
      directory: [{ files: '/usr/bin/second-brain\n%dir /usr/share/second-brain', install: 'mkdir -p %{buildroot}/usr/share/second-brain' }, /not a plain root-owned file/],
    };
    for (const [label, [options, reason]] of Object.entries(rejected)) {
      const result = check(buildRpm(topdir, label, options));
      assert.equal(result.status, 1, `${label} was accepted`);
      assert.match(result.stderr, reason, label);
    }

    // rpm reads a file that is not a package as a manifest of paths to open.
    const manifest = join(topdir, 'manifest.rpm');
    writeFileSync(manifest, `${good}\n`);
    assert.match(check(manifest).stderr, /not an RPM package/);
  } finally {
    rmSync(topdir, { recursive: true, force: true });
  }
});

// The privileged commands are stubbed: this checks the staging and exit status around them.
test('the test package helper exits 0 after an install and removes its staging copy', { skip: helperSkip }, () => {
  const dir = mkdtempSync(join(tmpdir(), 'sb-test-package-'));
  try {
    const candidate = join(dir, 'candidate.rpm');
    writeFileSync(candidate, 'package');
    const stubs = 'runuser() { shift 3; "$@"; }; rpm() { :; }; check_candidate() { :; }';
    const result = spawnSync('bash', ['-c', `source "$1"; ${stubs}; install_candidate "$2"; echo "$stage"`, 'install', helper, candidate], {
      encoding: 'utf8', env: { ...process.env, SUDO_USER: 'unused' },
    });
    assert.equal(result.status, 0, result.stderr);
    const stage = result.stdout.trim().split('\n').at(-1);
    assert.match(stage, /^\/var\/tmp\/second-brain-candidate\./);
    assert.equal(existsSync(stage), false, 'staging directory left behind');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// The helper's own install command runs through the installed rpm. The stub adds --test, --nodeps,
// a scratch database, and %_pkgverify_level set to all as on Fedora 45, so rpm verifies the package
// as Fedora 45 does but installs nothing and needs no root, and no rpm call the helper makes opens
// the system's package database. check_candidate runs unstubbed; runuser and the final query are
// stubbed.
test('the test package helper installs an unsigned build that verifies, and refuses one whose payload changed', { skip: helperSkip || (!rpmbuild && 'rpmbuild not installed') }, () => {
  const topdir = mkdtempSync(join(tmpdir(), 'sb-test-package-'));
  try {
    const db = join(topdir, 'rpmdb');
    // rpm creates the database in here itself. `rpmdb --initdb` cannot: SELinux on a Fedora desktop
    // keeps rpmdb out of ordinary directories.
    mkdirSync(db);
    const unsigned = buildRpm(topdir, 'unsigned');
    // The payload runs to the end of the file, so the last byte is a payload byte. check_candidate
    // reads only the headers, so this copy passes it, and only a payload digest can catch it.
    const bytes = readFileSync(unsigned);
    bytes[bytes.length - 1] ^= 0xff;
    const damaged = join(topdir, 'damaged.rpm');
    writeFileSync(damaged, bytes);

    const stubs = `runuser() { shift 3; "$@"; }
rpm() {
  if [[ $1 == -U ]]; then
    shift
    echo 'rpm -U reached'
    command rpm -U --test --nodeps --dbpath "$scratch_db" --define '_pkgverify_level all' "$@"
  elif [[ $* == '-q second-brain' ]]; then
    echo 'second-brain (test transaction, nothing installed)'
  else
    command rpm --dbpath "$scratch_db" "$@"
  fi
}`;
    const install = (rpm) => spawnSync('bash', ['-c', `source "$1"; scratch_db=$3; ${stubs}; install_candidate "$2"`, 'install', helper, rpm, db], {
      encoding: 'utf8', env: { ...process.env, SUDO_USER: 'unused' },
    });

    const accepted = install(unsigned);
    assert.equal(accepted.status, 0, accepted.stderr);
    assert.match(accepted.stdout, /^rpm -U reached$/m);

    const refused = install(damaged);
    const output = `${refused.stdout}${refused.stderr}`;
    assert.notEqual(refused.status, 0, 'a package with a damaged payload was accepted');
    assert.match(refused.stdout, /^rpm -U reached$/m, `refused before rpm -U: ${output}`);
    assert.match(output, /does not verify: [^\n]*digest: BAD/);
    assert.doesNotMatch(output, /no signature/);
  } finally {
    rmSync(topdir, { recursive: true, force: true });
  }
});

test('the test package helper refuses to run without sudo', { skip: helperSkip }, () => {
  const result = spawnSync('bash', [helper, 'remove-test-install'], { encoding: 'utf8', env: { ...process.env, SUDO_USER: '' } });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /run through sudo/);
});
