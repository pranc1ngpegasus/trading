// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use driver::{ClockError, next_session};
use trading_core::{CivilDate, Session};

const fn date(year: i32, month: u8, day: u8) -> CivilDate {
    CivilDate { year, month, day }
}

const fn session(index: u32, year: i32, month: u8, day: u8) -> Session {
    Session {
        index,
        date: date(year, month, day),
    }
}

#[test]
fn index_zero_then_one_on_the_next_date() {
    let first = next_session(None, date(2026, 12, 7)).expect("first session");
    assert_eq!(first, session(0, 2026, 12, 7));
    assert_eq!(
        next_session(Some(first), date(2026, 12, 8)),
        Ok(session(1, 2026, 12, 8))
    );
}

#[test]
fn the_same_date_is_rejected() {
    let first = next_session(None, date(2026, 12, 7)).expect("first session");
    assert_eq!(
        next_session(Some(first), date(2026, 12, 7)),
        Err(ClockError::SameDate(date(2026, 12, 7)))
    );
}

#[test]
fn a_date_that_goes_backwards_is_rejected() {
    let first = next_session(None, date(2026, 12, 7)).expect("first session");
    assert_eq!(
        next_session(Some(first), date(2026, 12, 6)),
        Err(ClockError::Earlier {
            previous: date(2026, 12, 7),
            close: date(2026, 12, 6),
        })
    );
    assert_eq!(
        next_session(Some(first), date(2026, 11, 30)),
        Err(ClockError::Earlier {
            previous: date(2026, 12, 7),
            close: date(2026, 11, 30),
        })
    );
    assert_eq!(
        next_session(Some(first), date(2025, 12, 31)),
        Err(ClockError::Earlier {
            previous: date(2026, 12, 7),
            close: date(2025, 12, 31),
        })
    );
}

#[test]
fn a_two_day_gap_keeps_the_index_consecutive() {
    let first = next_session(None, date(2026, 12, 7)).expect("first session");
    assert_eq!(
        next_session(Some(first), date(2026, 12, 9)),
        Ok(session(1, 2026, 12, 9))
    );
}

#[test]
fn a_holiday_does_not_skip_an_index() {
    // 2026-12-04 is the Friday before Monday 2026-12-07.
    let friday = next_session(None, date(2026, 12, 4)).expect("friday");
    assert_eq!(
        next_session(Some(friday), date(2026, 12, 7)),
        Ok(session(1, 2026, 12, 7))
    );
}

#[test]
fn the_next_calendar_day_can_cross_a_month_or_a_year() {
    let month_end = session(4, 2026, 1, 31);
    assert_eq!(
        next_session(Some(month_end), date(2026, 2, 1)),
        Ok(session(5, 2026, 2, 1))
    );
    let year_end = session(4, 2026, 12, 31);
    assert_eq!(
        next_session(Some(year_end), date(2027, 1, 1)),
        Ok(session(5, 2027, 1, 1))
    );
}

#[test]
fn the_last_index_has_no_successor() {
    let last = session(u32::MAX, 2026, 12, 7);
    assert_eq!(
        next_session(Some(last), date(2026, 12, 8)),
        Err(ClockError::Exhausted)
    );
    assert_eq!(
        next_session(Some(session(u32::MAX - 1, 2026, 12, 7)), date(2026, 12, 8)),
        Ok(session(u32::MAX, 2026, 12, 8))
    );
}

#[test]
fn a_date_that_is_not_later_wins_over_an_exhausted_index() {
    let last = session(u32::MAX, 2026, 12, 7);
    assert_eq!(
        next_session(Some(last), date(2026, 12, 7)),
        Err(ClockError::SameDate(date(2026, 12, 7)))
    );
    assert_eq!(
        next_session(Some(last), date(2026, 12, 6)),
        Err(ClockError::Earlier {
            previous: date(2026, 12, 7),
            close: date(2026, 12, 6),
        })
    );
}

mod properties {
    use std::cmp::Ordering;

    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn a_later_civil_date_advances_by_one_and_an_earlier_one_does_not(
            previous_epoch in 0i64..80_000,
            close_epoch in 0i64..80_000,
            index in 0u32..u32::MAX,
        ) {
            let previous_date = CivilDate::from_epoch_days(previous_epoch);
            let close = CivilDate::from_epoch_days(close_epoch);
            let previous = Session {
                index,
                date: previous_date,
            };
            let result = next_session(Some(previous), close);
            match close.cmp(&previous_date) {
                Ordering::Greater => {
                    let session = result.expect("a later date advances");
                    prop_assert_eq!(session.index, index + 1);
                    prop_assert_eq!(session.date, close);
                }
                Ordering::Equal => {
                    prop_assert_eq!(result, Err(ClockError::SameDate(close)));
                }
                Ordering::Less => {
                    prop_assert_eq!(
                        result,
                        Err(ClockError::Earlier {
                            previous: previous_date,
                            close,
                        })
                    );
                }
            }
        }

        #[test]
        fn the_maximum_index_rejects_every_later_date(
            previous_epoch in 0i64..80_000,
            gap in 1i64..400,
        ) {
            let previous_date = CivilDate::from_epoch_days(previous_epoch);
            let close = CivilDate::from_epoch_days(previous_epoch + gap);
            let previous = Session {
                index: u32::MAX,
                date: previous_date,
            };
            prop_assert!(close > previous_date);
            prop_assert_eq!(next_session(Some(previous), close), Err(ClockError::Exhausted));
        }
    }
}
