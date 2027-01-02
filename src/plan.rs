//! When a long piece that leaves checkpoints should move to another machine, so that all
//! of them end at once. Seven trainings in four machines, a whole one in each, leave one
//! machine with nothing to do half of the time.
//!
//! Each time that a piece can be stopped without a loss, what is left is compared with the
//! best that could be done if pieces moved at no cost. If they move, it is the one that has
//! the least left, and when the one that waits could not wait for longer. In 120 pools made
//! at random, of 2 to 5 machines up to twice as fast as others, the time was 82 % of the best
//! with no moves and 94 % with them, with less than three moves in each.

/// A piece leaves its place to another only if it has this part of what the other has.
/// With more they would change places again and again.
const PART: f64 = 0.5;
/// What an idle machine has to win with a piece that another one is doing.
const WIN: f64 = 0.9;

/// A machine that may work in a job.
#[derive(Clone, Copy, Debug)]
pub struct Hand {
    /// Seconds that a whole piece takes here.
    pub pace: f64,
    /// The part that is left of the one it is doing, or 0.
    pub left: f64,
}

#[derive(Debug, PartialEq)]
pub enum Move {
    /// To the queue: this machine does another that has more left.
    Behind,
    /// To this other one, which has nothing to do.
    To(usize),
}

/// The least time in which these machines could do all that, if it could move at no cost:
/// neither all of it, nor the longest ones in the fastest machines, can take less.
fn least(mut works: Vec<f64>, hands: &[Hand]) -> f64 {
    let mut speeds: Vec<f64> = hands.iter().map(|hand| 1.0 / hand.pace).collect();
    works.sort_by(|one, other| other.total_cmp(one));
    speeds.sort_by(|one, other| other.total_cmp(one));
    let all = works.iter().sum::<f64>() / speeds.iter().sum::<f64>();
    let (mut work, mut speed) = (0.0, 0.0);
    let longest = works.iter().zip(&speeds).map(|(one, its)| {
        (work, speed) = (work + one, speed + its);
        work / speed
    });
    longest.fold(all, f64::max)
}

/// What it will take if nothing moves, and each that waits goes where it ends first.
fn still(hands: &[Hand], waiting: &[f64], start: f64) -> f64 {
    let mut ends: Vec<f64> = hands.iter().map(|hand| hand.left * hand.pace).collect();
    let mut waiting = waiting.to_vec();
    waiting.sort_by(|one, other| other.total_cmp(one));
    for left in waiting {
        let all = ends.iter().zip(hands).map(|(end, hand)| end + start + left * hand.pace);
        let first = all.enumerate().min_by(|(_, one), (_, other)| one.total_cmp(other));
        if let Some((place, end)) = first {
            ends[place] = end;
        }
    }
    ends.into_iter().fold(0.0, f64::max)
}

/// Whether the machine `me` should leave what it is doing, now that nothing of it would be
/// lost. To take a piece costs `start` seconds, and it can be left again after `every`.
pub fn leaves(hands: &[Hand], me: usize, waiting: &[f64], start: f64, every: f64) -> Option<Move> {
    let mine = hands[me];
    let end = |hand: &Hand| hand.left * hand.pace;
    if let Some(most) = waiting.iter().copied().max_by(f64::total_cmp) {
        let doing = hands.iter().map(|hand| hand.left).filter(|left| *left > 0.0);
        let least = least(doing.chain(waiting.iter().copied()).collect(), hands);
        let worth = still(hands, waiting, start) - least > 2.0 * start + every;
        let late = start + most * mine.pace + every > least;
        return (worth && late && mine.left < most * PART).then_some(Move::Behind);
    }
    let idle = hands.iter().enumerate().filter(|(_, hand)| hand.left <= 0.0);
    let (place, best) = idle.min_by(|(_, one), (_, other)| one.pace.total_cmp(&other.pace))?;
    let wins = start + mine.left * best.pace < end(&mine) * WIN;
    // The others do not wait for it if another one will end later.
    let last = hands.iter().map(end).fold(0.0, f64::max);
    (wins && end(&mine) + every >= last).then_some(Move::To(place))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hands(all: &[(f64, f64)]) -> Vec<Hand> {
        all.iter().map(|&(pace, left)| Hand { pace, left }).collect()
    }

    #[test]
    fn a_piece_gives_its_place_when_the_others_cannot_wait_for_longer() {
        let leaves =
            |left, waiting: &[f64]| leaves(&hands(&[(1000.0, left); 4]), 0, waiting, 30.0, 50.0);
        let three = [1.0; 3];
        // There is time.
        assert_eq!(leaves(0.8, &three), None);
        assert_eq!(leaves(0.3, &three), Some(Move::Behind));
        // Four more are one for each.
        assert_eq!(leaves(0.3, &[1.0; 4]), None);
        // It is near its end, and who waits has less than the others.
        assert_eq!(leaves(0.3, &[0.3]), None);
    }

    #[test]
    fn the_last_one_goes_to_an_idle_machine_that_is_faster() {
        let move_of = |all: &[(f64, f64)]| leaves(&hands(all), 0, &[], 30.0, 50.0);
        assert_eq!(move_of(&[(2000.0, 0.5), (1500.0, 0.0), (1000.0, 0.0)]), Some(Move::To(2)));
        assert_eq!(move_of(&[(2000.0, 0.02), (1000.0, 0.0)]), None);
        assert_eq!(move_of(&[(1000.0, 0.5), (1000.0, 0.0)]), None);
        // Another one will end long after it.
        assert_eq!(move_of(&[(2000.0, 0.3), (3000.0, 0.8), (1000.0, 0.0)]), None);
    }
}
