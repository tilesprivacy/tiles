use std::{
    ops::Bound,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use dialog_ucan::time::{TimeRange, Timestamp};

pub mod config;
pub mod crypto;
pub mod hf_model_downloader;
pub mod installer;
pub mod lexicons;
pub mod modelfile;
pub mod shell_path;
pub mod uninstaller;

pub fn get_unix_time_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_millis() as u64
}

pub fn get_seconds_from_timerange(timerange: TimeRange) -> Result<u64> {
    let Bound::Included(timestamp) = timerange.expiration else {
        bail!("expected an included timestamp")
    };

    Ok(timestamp
        .to_unix()
        .saturating_sub(Timestamp::now().to_unix()))
}

pub fn test_logger() {
    let _ = env_logger::builder().is_test(true).try_init();
}

#[cfg(test)]
mod test {
    use super::*;
    use dialog_ucan::time::{TimeRange, Timestamp};

    #[test]
    fn test_returning_valid_seconds() {
        let tr = TimeRange::new(
            Some(Timestamp::now()),
            Some(Timestamp::five_minutes_from_now()),
        );
        let sec = get_seconds_from_timerange(tr).unwrap();
        assert!(sec > 0 && sec <= 300);
    }

    #[test]
    fn expired_timerange_returns_zero_seconds() {
        let expired =
            Timestamp::new(SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
        let tr = TimeRange::new(None, Some(expired));

        assert_eq!(0, get_seconds_from_timerange(tr).unwrap());
    }

    #[test]
    fn unbounded_timerange_has_no_timeout() {
        let tr = TimeRange::new(None, None);

        assert!(get_seconds_from_timerange(tr).is_err());
    }
}
