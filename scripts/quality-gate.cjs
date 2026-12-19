function check(needs) {
  // `rust-platforms` type-checks the shared crates and runs the platform-independent
  // Rust suites on a real Windows runner, so the port's platform gate fails the
  // release if those regress. `rust-packaged-native` installs and drives the actual
  // Windows bundle, so it must gate too. macOS CI is deferred for issue #106.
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
