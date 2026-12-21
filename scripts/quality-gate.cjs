function check(needs, { rust = false, partial = false } = {}) {
  const required = ['release-plan', 'desktop', 'linux-ssh', 'linux-suites', 'linux-preview', 'linux-cleanup', 'coverage', 'rust-platforms', 'rust-packaged-native', 'android', 'companion-coverage'];
  const candidateJobs = ['rust-linux-candidate', 'rust-macos-candidate'];
  if (!rust) required.push('electron-macos');
  if (rust) {
    if (partial) throw Error('The Rust release gate requires fresh candidates for every desktop target');
    required.push(...candidateJobs);
  }
  for (const name of required) {
    if (needs[name]?.result !== 'success') throw Error(`${name}: ${needs[name]?.result || 'missing'} (success required)`);
  }
  for (const [name, job] of Object.entries(needs)) {
    if (job.result === 'skipped' && (candidateJobs.includes(name) || rust && name === 'electron-macos')) continue;
    if (job.result !== 'success') throw Error(`${name}: ${job.result}`);
  }
}
module.exports = { check };
if (require.main === module) {
  try {
    check(JSON.parse(process.env.QUALITY_GATE_NEEDS), {
      rust: process.env.QUALITY_GATE_RUST_RELEASE === 'true',
      partial: process.env.QUALITY_GATE_RUST_PARTIAL === 'true',
    });
    console.log('All required jobs succeeded');
  }
  catch (error) { console.error(error.message); process.exitCode = 1; }
}
