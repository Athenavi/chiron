//! Version rules shared by build scripts, the release tool, and the updater.

use semver::Version;

use crate::error::UpdateError;

/// The project version is `V<major>.<YYMMDD>.<seq>` in user-facing/tag form.
/// Windows PE/NSIS fixed versions only have four 16-bit fields, so the date
/// part is split into `YY` and `MMDD`: `2.270101.1 -> 2.27.101.1`.
pub const WINDOWS_FILE_VERSION_SCHEME: &str = "major.YY.MMDD.seq";

pub fn windows_file_version(raw: &str) -> Result<[u16; 4], UpdateError> {
    let version =
        Version::parse(raw).map_err(|error| UpdateError::Version(format!("{raw}: {error}")))?;
    if version.to_string() != raw {
        return Err(UpdateError::Version(format!(
            "{raw} is not in canonical semver form"
        )));
    }
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() != 3 {
        return Err(UpdateError::Version(format!(
            "{raw} must have three numeric segments"
        )));
    }
    let major = parts[0]
        .parse::<u16>()
        .map_err(|_| UpdateError::Version(format!("{raw}: invalid major")))?;
    let date = parts[1];
    if date.len() != 6 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(UpdateError::Version(format!(
            "{raw}: minor must be YYMMDD with exactly six digits"
        )));
    }
    let yy = date[0..2]
        .parse::<u16>()
        .map_err(|_| UpdateError::Version(format!("{raw}: invalid YY")))?;
    let mmdd = date[2..6]
        .parse::<u16>()
        .map_err(|_| UpdateError::Version(format!("{raw}: invalid MMDD")))?;
    let month = (mmdd / 100) as u8;
    let day = (mmdd % 100) as u8;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(2027, month) {
        return Err(UpdateError::Version(format!(
            "{raw}: MMDD {mmdd:04} is not a valid calendar date"
        )));
    }
    let seq = parts[2]
        .parse::<u16>()
        .map_err(|_| UpdateError::Version(format!("{raw}: sequence exceeds 65535")))?;
    if seq == 0 {
        return Err(UpdateError::Version(format!(
            "{raw}: sequence must be >= 1"
        )));
    }
    Ok([major, yy, mmdd, seq])
}

pub fn windows_file_version_text(raw: &str) -> Result<String, UpdateError> {
    let [major, yy, mmdd, seq] = windows_file_version(raw)?;
    Ok(format!("{major}.{yy}.{mmdd}.{seq}"))
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_version_maps_to_four_16_bit_windows_fields() {
        assert_eq!(windows_file_version("2.270101.1").unwrap(), [2, 27, 101, 1]);
        assert_eq!(
            windows_file_version_text("2.270101.1").unwrap(),
            "2.27.101.1"
        );
    }

    #[test]
    fn invalid_or_ambiguous_versions_are_rejected() {
        for bad in [
            "0.1.0",
            "2.270132.1",
            "2.271332.1",
            "2.270101.0",
            "2.270101.65536",
            "2.1.0",
            "2.270101",
            "2.270101.1-rc.1",
            "2.010101.1",
            "02.270101.1",
        ] {
            assert!(windows_file_version(bad).is_err(), "{bad} must be rejected");
        }
        assert_eq!(
            windows_file_version("2.991231.65535").unwrap(),
            [2, 99, 1231, 65535]
        );
    }
}
