"""Inject the exact parent implementation and fixture only into a disposable tree."""
import pathlib
import sys

candidate, baseline = map(pathlib.Path, sys.argv[1:3])
s = candidate.read_text()
old = baseline.read_text().split('#[cfg(test)]')[0].replace('//!', '//', 1)
old = old.replace('pub fn normalize_srgb', 'pub(super) fn normalize_srgb')
old = old.replace('pub fn srgb_icc_profile() -> Result<Vec<u8>, ImageDecodeError> {\n    srgb().encode().map_err(|_| ImageDecodeError::ColorProfile)\n}', '')
assert 'mod baseline {' not in s
i = s.index('    let Some(profile) = profile.filter')
s = s[:i] + '''    #[cfg(test)]
    if std::env::var_os("JWM_PRIVATE_ICC_BASELINE").is_some() {
        return baseline::normalize_srgb(samples, profile, cancel);
    }
''' + s[i:]
fixture = pathlib.Path(__file__).with_name('fixture.rs').read_text()
candidate.write_text(s + '\n#[cfg(test)]\nmod baseline {\n' + old + '\n}\n' + fixture)
