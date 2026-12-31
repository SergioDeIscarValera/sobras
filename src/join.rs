//! Puts together what the pieces of a range printed: number by number, each
//! with the one in the same place of the others.

use std::fmt;

use clap::ValueEnum;

use crate::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Join {
    Sum,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Number {
    /// Exact, or it is an error.
    Whole(i128),
    /// With what the sum has lost by rounding.
    Real(f64, f64),
}

impl Number {
    fn read(text: &str) -> Result<Self> {
        if let Ok(whole) = text.parse() {
            return Ok(Self::Whole(whole));
        }
        let real = text.parse().map_err(|_| format!("{text:?} is not a number"))?;
        Ok(Self::Real(real, 0.0))
    }

    fn value(self) -> f64 {
        match self {
            Self::Whole(whole) => whole as f64,
            // An infinite sum has lost nothing that can be told.
            Self::Real(sum, lost) if lost.is_finite() => sum + lost,
            Self::Real(sum, _) => sum,
        }
    }

    pub fn join(self, other: Self, how: Join) -> Result<Self> {
        if let (Self::Whole(one), Self::Whole(two)) = (self, other) {
            return Ok(Self::Whole(match how {
                Join::Sum => one.checked_add(two).ok_or("the sum does not fit in 128 bits")?,
                Join::Min => one.min(two),
                Join::Max => one.max(two),
            }));
        }
        let (one, two) = (self.value(), other.value());
        if one.is_nan() || two.is_nan() {
            // The least of the others would hide that something went wrong.
            return Ok(Self::Real(f64::NAN, 0.0));
        }
        Ok(match how {
            Join::Min => Self::Real(one.min(two), 0.0),
            Join::Max => Self::Real(one.max(two), 0.0),
            Join::Sum => {
                // Neumaier: what one addition rounds is kept for the end.
                let (sum, lost) = match self {
                    Self::Real(sum, lost) => (sum, lost),
                    Self::Whole(whole) => (whole as f64, 0.0),
                };
                let new = sum + two;
                let (large, small) = if sum.abs() >= two.abs() { (sum, two) } else { (two, sum) };
                Self::Real(new, lost + ((large - new) + small))
            }
        })
    }
}

impl fmt::Display for Number {
    fn fmt(&self, to: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Whole(whole) => write!(to, "{whole}"),
            // With its point even if it is whole, so that nobody takes it for exact.
            Self::Real(..) => write!(to, "{:?}", self.value()),
        }
    }
}

/// What the pieces add up to until now, in the lines that they print.
pub struct Total {
    how: Join,
    lines: Option<Vec<Vec<Number>>>,
}

impl Total {
    pub fn new(how: Join) -> Self {
        Self { how, lines: None }
    }

    pub fn add(&mut self, text: &str) -> Result<()> {
        let read = |line: &str| line.split_whitespace().map(Number::read).collect::<Result<_>>();
        self.add_lines(text.lines().map(read).collect::<Result<_>>()?)
    }

    pub fn add_number(&mut self, number: Number) -> Result<()> {
        self.add_lines(vec![vec![number]])
    }

    fn add_lines(&mut self, lines: Vec<Vec<Number>>) -> Result<()> {
        let Some(known) = &mut self.lines else {
            self.lines = Some(lines);
            return Ok(());
        };
        let shape = |lines: &[Vec<Number>]| lines.iter().map(Vec::len).collect::<Vec<_>>();
        if shape(known) != shape(&lines) {
            return Err("it did not print as many numbers as the others".into());
        }
        for (known, new) in known.iter_mut().flatten().zip(lines.into_iter().flatten()) {
            *known = known.join(new, self.how)?;
        }
        Ok(())
    }
}

impl fmt::Display for Total {
    fn fmt(&self, to: &mut fmt::Formatter) -> fmt::Result {
        for line in self.lines.iter().flatten() {
            let line: Vec<_> = line.iter().map(Number::to_string).collect();
            writeln!(to, "{}", line.join(" "))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(how: Join, texts: &[&str]) -> Result<String> {
        let mut total = Total::new(how);
        texts.iter().try_for_each(|text| total.add(text))?;
        Ok(total.to_string())
    }

    #[test]
    fn joins_each_number_with_those_in_its_place() {
        let texts = ["3 -1\n0.5\n", "4 7\n0.25\n", "1 2\n1\n"];
        assert_eq!(all(Join::Sum, &texts).unwrap(), "8 8\n1.75\n");
        assert_eq!(all(Join::Min, &texts).unwrap(), "1 -1\n0.25\n");
        assert_eq!(all(Join::Max, &texts).unwrap(), "4 7\n1.0\n");
    }

    #[test]
    fn whole_numbers_are_exact_and_the_others_lose_little() {
        let large = u64::MAX.to_string();
        assert_eq!(all(Join::Sum, &[&large, &large]).unwrap(), "36893488147419103230\n");
        let most = i128::MAX.to_string();
        assert!(all(Join::Sum, &[&most, "1"]).is_err());
        assert_eq!(all(Join::Sum, &["1e100", "1.0", "-1e100"]).unwrap(), "1.0\n");
        assert_eq!(all(Join::Sum, &["inf", "1.5"]).unwrap(), "inf\n");
        assert_eq!(all(Join::Min, &["1", "NaN", "0.5"]).unwrap(), "NaN\n");
    }

    #[test]
    fn what_does_not_match_is_an_error_and_not_a_wrong_result() {
        assert!(all(Join::Sum, &["1 2", "3"]).is_err());
        assert!(all(Join::Sum, &["1", ""]).is_err());
        assert!(all(Join::Sum, &["one"]).is_err());
    }
}
