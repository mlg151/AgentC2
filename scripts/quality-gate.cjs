function check(needs) {
  // `rust-platforms` type-checks the shared crates and runs the platform-independent
  // Rust suites on real Windows and macOS runners, so the port's platform gate
  // fails the release if those regress.
  // Linux packaged checks are in linux-ssh; the other three native targets
  // are a separate matrix. A failed, cancelled or missing matrix cannot pass.
  const required = ['desktop', 'linux-ssh', 'linux-cleanup', 'coverage', 'rust-platforms', 'rust-packaged-native', 'android', 'companion-coverage'];
  for (const name of required) {
    if (needs[name]?.result !== 'success') throw Error(`${name}: ${needs[name]?.result || 'missing'} (success required)`);
  }
  for (const [name, job] of Object.entries(needs)) if (job.result !== 'success') throw Error(`${name}: ${job.result}`);
}
module.exports = { check };
if (require.main === module) {
  try { check(JSON.parse(process.env.QUALITY_GATE_NEEDS)); console.log('All required jobs succeeded'); }
  catch (error) { console.error(error.message); process.exitCode = 1; }
}
