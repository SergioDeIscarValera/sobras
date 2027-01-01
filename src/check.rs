//! Tells whether two machines gave the same for a piece.

use crate::id::Key;
use crate::protocol::{Checked, Outcome, Printed};

/// Two graphics cards round in their own way: numbers that are not whole are
/// the same if they differ in less than this part.
const NEAR: f64 = 1e-4;
/// Times that a machine does a piece when they do not agree.
const TIMES: usize = 2;

/// What a machine gave for a piece that more than one does.
pub struct Answer {
    pub key: Key,
    pub host: String,
    pub outcome: Outcome,
}

/// What all of them mean, once nobody else is going to do the piece.
pub struct Verdict {
    pub result: Result<Outcome, String>,
    /// Where the result is from.
    pub host: String,
    pub checked: Checked,
    pub wrong: Vec<Key>,
}

/// Whether a machine may do the piece again, among those that can do the job.
/// Those that have done it go last, and one alone cannot check itself.
pub fn may(answers: &[Answer], key: &Key, all: &[Key]) -> bool {
    let times = |key: &Key| answers.iter().filter(|answer| answer.key == *key).count();
    let mine = times(key);
    let alone = answers.iter().all(|answer| answer.key == *key);
    mine < TIMES && !(alone && mine > 0) && all.iter().all(|other| times(other) >= mine)
}

/// The first two answers that are the same from different machines.
pub fn agreed(answers: &[Answer]) -> Option<(usize, usize)> {
    let pairs = (0..answers.len()).flat_map(|two| (0..two).map(move |one| (one, two)));
    pairs.into_iter().find(|&(one, two)| {
        let (one, two) = (&answers[one], &answers[two]);
        one.key != two.key && same(&one.outcome, &two.outcome)
    })
}

pub fn judge(mut answers: Vec<Answer>) -> Verdict {
    let Some((one, two)) = agreed(&answers) else {
        let mut hosts: Vec<String> = answers.iter().map(|answer| answer.host.clone()).collect();
        hosts.sort();
        hosts.dedup();
        let first = answers.swap_remove(0);
        let several = answers.iter().any(|answer| answer.key != first.key);
        let result = if several {
            Err(format!("{} gave different results", hosts.join(" and ")))
        } else {
            Ok(first.outcome)
        };
        return Verdict {
            result,
            host: first.host,
            checked: Checked::default(),
            wrong: Vec::new(),
        };
    };
    let right = &answers[one].outcome;
    let (mut hosts, mut wrong) = (Vec::new(), Vec::new());
    for answer in answers.iter().filter(|answer| !same(&answer.outcome, right)) {
        if !hosts.contains(&answer.host) {
            hosts.push(answer.host.clone());
            wrong.push(answer.key);
        }
    }
    let checked = Checked { by: Some(answers[two].host.clone()), wrong: hosts };
    let first = answers.swap_remove(one);
    Verdict { result: Ok(first.outcome), host: first.host, checked, wrong }
}

fn same(one: &Outcome, two: &Outcome) -> bool {
    let (
        Outcome::Ended { code: first, output: said, files: made, .. },
        Outcome::Ended { code: second, output: also_said, files: also_made, .. },
    ) = (one, two)
    else {
        return false;
    };
    let printed = match (said, also_said) {
        (Printed::Text(one), Printed::Text(two)) => one == two || near(one, two),
        (one, two) => one == two,
    };
    let files = made.len() == also_made.len() && made.iter().all(|file| also_made.contains(file));
    first == second && printed && files
}

/// Whether two texts only differ in the last digits of some numbers.
fn near(one: &str, two: &str) -> bool {
    let words = |text: &str| text.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    let (one, two) = (words(one), words(two));
    one.len() == two.len()
        && one.iter().zip(&two).all(|(one, two)| {
            let whole = one.parse::<i128>().is_ok() && two.parse::<i128>().is_ok();
            let (Ok(x), Ok(y)) = (one.parse::<f64>(), two.parse::<f64>()) else {
                return one == two;
            };
            one == two || (!whole && (x - y).abs() <= NEAR * x.abs().max(y.abs()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;

    fn answer(who: u8, text: &str) -> Answer {
        let nothing = Printed::Text(String::new());
        let output = Printed::Text(text.into());
        let (code, files, seconds, need) = (0, Vec::new(), 1.0, None);
        let outcome =
            Outcome::Ended { code, output, errors: nothing, files, seconds, size: 1.0, need };
        Answer { key: Id([who; 32]), host: who.to_string(), outcome }
    }

    #[test]
    fn only_the_last_digits_of_what_is_not_whole_may_change() {
        let same = |one, two| same(&answer(1, one).outcome, &answer(2, two).outcome);
        assert!(same("7 2.50000\n", "7 2.50001\n"));
        assert!(same("1.0e30", "1.00001e30"));
        assert!(same("138", "138.0001"));
        assert!(!same("7 2.5", "7 2.6"));
        assert!(!same("1000000000", "1000000001"));
        assert!(!same("7 2.5", "7"));
        assert!(!same("NaN", "2.5"));
        assert!(same("done", "done"));
        assert!(!same("done", "gone"));
    }

    #[test]
    fn two_that_agree_say_who_is_wrong() {
        let verdict = judge(vec![answer(1, "8"), answer(2, "7"), answer(3, "7")]);
        assert_eq!((verdict.host.as_str(), verdict.wrong), ("2", vec![Id([1; 32])]));
        assert_eq!(verdict.checked, Checked { by: Some("3".into()), wrong: vec!["1".into()] });
        // Twice the same machine proves nothing.
        let verdict = judge(vec![answer(1, "8"), answer(2, "7"), answer(1, "8"), answer(2, "7")]);
        assert_eq!(verdict.result.unwrap_err(), "1 and 2 gave different results");
        let verdict = judge(vec![answer(1, "8")]);
        assert!(verdict.result.is_ok() && verdict.checked == Checked::default());
    }

    #[test]
    fn those_that_have_not_done_it_go_first() {
        let [a, b, c] = [1, 2, 3].map(|who| Id([who; 32]));
        let once = [answer(1, "8")];
        assert!(!may(&once, &a, &[a, b]) && may(&once, &b, &[a, b]));
        assert!(!may(&once, &a, &[a]));
        let differ = [answer(1, "8"), answer(2, "7")];
        assert!(!may(&differ, &a, &[a, b, c]) && may(&differ, &c, &[a, b, c]));
        assert!(may(&differ, &a, &[a, b]) && may(&differ, &b, &[a, b]));
    }
}
