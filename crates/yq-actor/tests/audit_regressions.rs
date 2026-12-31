//! M2 black-box regression tests for `yq-actor`.

use chrono::{Duration, Utc};
use yq_actor::{ActorState, advance_state};

#[test]
fn advance_state_saturates_i16_energy_and_intimacy() {
    let now = Utc::now();
    let prev_hi = ActorState {
        energy: i16::MAX,
        intimacy: i16::MAX,
        last_interaction_at: now - Duration::hours(10),
        ..ActorState::initial("reg:hi", now)
    };
    let next_hi = advance_state(&prev_hi, "hello world", now, 12, None);
    assert!((15..=100).contains(&next_hi.energy));
    assert_eq!(next_hi.intimacy, 100);

    let prev_lo = ActorState {
        energy: i16::MIN,
        intimacy: i16::MIN,
        last_interaction_at: now,
        ..ActorState::initial("reg:lo", now)
    };
    let next_lo = advance_state(&prev_lo, "hi", now, 12, None);
    assert_eq!(next_lo.energy, 15);
    assert_eq!(next_lo.intimacy, i16::MIN);
}

#[test]
fn advance_state_recovers_from_nan_and_infinite_moods() {
    let now = Utc::now();
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let prev = ActorState {
            mood_valence: bad,
            mood_arousal: bad,
            ..ActorState::initial("reg:nan", now)
        };
        let next = advance_state(&prev, "今天很开心", now, 23, None);
        assert!(next.mood_valence.is_finite());
        assert!((-1.0..=1.0).contains(&next.mood_valence));
        assert!(next.mood_arousal.is_finite());
        assert!((0.0..=1.0).contains(&next.mood_arousal));
    }
}
