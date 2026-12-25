//! Links between what one import brings in, of which none may lead back to
//! where it began (P80). There may be many of them, so that following all of
//! them for each new one would take minutes.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{StoreError, StoreResult};

/// How many links are looked at in one import before it is given up. Only links
/// that were made to be difficult come near it.
const MOST_STEPS: usize = 10_000_000;

/// What is above what. Each has at most one above it.
#[derive(Debug, Default)]
pub struct Above {
    direct: BTreeMap<String, String>,
    /// Something further up, so that nobody goes the same way twice.
    far: HashMap<String, String>,
}

impl Above {
    fn top(&mut self, of: &str) -> String {
        let mut top = of;
        let mut way = Vec::new();
        while let Some(next) = self.far.get(top) {
            way.push(top.to_owned());
            top = next;
        }
        let top = top.to_owned();
        for one in way {
            self.far.insert(one, top.clone());
        }
        top
    }

    /// Put one above another. False when that would lead back to it. What
    /// already has one above it keeps that.
    pub fn put(&mut self, above: &str, below: &str) -> bool {
        let top = self.top(above);
        if self.direct.contains_key(below) {
            return true;
        }
        if top == below {
            return false;
        }
        self.direct.insert(below.to_owned(), above.to_owned());
        self.far.insert(below.to_owned(), top);
        true
    }

    /// All that has one above it, with that one. What is further up comes first.
    pub fn from_top(&self) -> Vec<(&str, &str)> {
        let mut below: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (one, above) in &self.direct {
            below.entry(above).or_default().push(one);
        }
        let tops = below.keys().copied();
        let mut open: Vec<_> = tops.filter(|top| !self.direct.contains_key(*top)).collect();
        let mut all = Vec::with_capacity(self.direct.len());
        while let Some(above) = open.pop() {
            for one in below.get(above).into_iter().flatten().copied() {
                all.push((one, above));
                open.push(one);
            }
        }
        all
    }
}

/// What has to be done before what. Everything has a place in a line, and each
/// link leads to a later place. Only what is between two places is looked at
/// when a link does not (Pearce and Kelly, "A dynamic topological sort
/// algorithm for directed acyclic graphs", 2006).
#[derive(Debug, Default)]
pub struct Before {
    known: HashMap<String, usize>,
    places: Vec<i64>,
    /// The first and the last place that is taken.
    ends: (i64, i64),
    later: Vec<Vec<usize>>,
    earlier: Vec<Vec<usize>>,
    links: HashSet<(usize, usize)>,
    steps: usize,
}

impl Before {
    /// What is new gets a place at one end. There its first link leads the right
    /// way, also when a long chain is told from its end.
    fn number(&mut self, of: &str, is_first: bool) -> usize {
        if let Some(number) = self.known.get(of) {
            return *number;
        }
        let number = self.places.len();
        self.known.insert(of.to_owned(), number);
        let place = if is_first {
            self.ends.0 -= 1;
            self.ends.0
        } else {
            self.ends.1 += 1;
            self.ends.1
        };
        self.places.push(place);
        self.later.push(Vec::new());
        self.earlier.push(Vec::new());
        number
    }

    /// All that is reached from one on links that lead one way, and that has a
    /// fitting place.
    fn reached(
        &self,
        from: usize,
        links: &[Vec<usize>],
        fits: impl Fn(i64) -> bool,
        steps: &mut usize,
    ) -> StoreResult<Vec<usize>> {
        let mut seen = HashSet::from([from]);
        let mut all = vec![from];
        let mut at = 0;
        while let Some(one) = all.get(at).copied() {
            at += 1;
            *steps += links[one].len();
            if *steps > MOST_STEPS {
                return Err(StoreError::Conflict(
                    "too many tasks block each other to see whether any of them can begin"
                        .to_owned(),
                ));
            }
            let next = links[one].iter().copied();
            for next in next.filter(|next| fits(self.places[*next])) {
                if seen.insert(next) {
                    all.push(next);
                }
            }
        }
        Ok(all)
    }

    /// Say that one comes before another. False when the other already comes
    /// before it.
    pub fn put(&mut self, first: &str, then: &str) -> StoreResult<bool> {
        let (first, then) = (self.number(first, true), self.number(then, false));
        if first == then {
            return Ok(false);
        }
        if self.links.contains(&(first, then)) {
            return Ok(true);
        }
        let (high, low) = (self.places[first], self.places[then]);
        if low < high {
            let mut steps = self.steps;
            let after = self.reached(then, &self.later, |place| place <= high, &mut steps)?;
            if after.contains(&first) {
                self.steps = steps;
                return Ok(false);
            }
            let prior = self.reached(first, &self.earlier, |place| place >= low, &mut steps)?;
            self.steps = steps;
            // They keep their places among each other, but share them anew.
            let sorted = |mut some: Vec<usize>| {
                some.sort_unstable_by_key(|one| self.places[*one]);
                some
            };
            let moved = [sorted(prior), sorted(after)].concat();
            let mut places: Vec<_> = moved.iter().map(|one| self.places[*one]).collect();
            places.sort_unstable();
            for (one, place) in moved.into_iter().zip(places) {
                self.places[one] = place;
            }
        }
        self.links.insert((first, then));
        self.later[first].push(then);
        self.earlier[then].push(first);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_above_itself() {
        let mut above = Above::default();
        assert!(above.put("a", "b"));
        assert!(above.put("b", "c"));
        assert!(!above.put("c", "a"));
        assert!(!above.put("x", "x"));
        // It has one already.
        assert!(above.put("x", "c"));
        assert!(above.put("x", "a"));
        assert_eq!(above.from_top(), [("a", "x"), ("b", "a"), ("c", "b")]);
        // A long line, from below and from above.
        let mut long = Above::default();
        for at in 0..20_000 {
            assert!(long.put(&(at + 1).to_string(), &at.to_string()));
        }
        assert!(!long.put("0", "20000"));
        assert_eq!(long.from_top().len(), 20_000);
        assert_eq!(long.from_top()[0], ("19999", "20000"));
    }

    #[test]
    fn nothing_waits_for_itself() {
        let mut before = Before::default();
        let mut put = |first: &str, then: &str| before.put(first, then).unwrap();
        assert!(put("c", "d") && put("b", "c") && put("a", "b"));
        assert!(put("a", "b"));
        assert!(!put("d", "a") && !put("c", "b") && !put("a", "a"));
        assert!(put("a", "d") && put("x", "a") && !put("d", "x"));
        let mut long = Before::default();
        for at in (0..20_000).rev() {
            assert!(long.put(&at.to_string(), &(at + 1).to_string()).unwrap());
        }
        assert!(!long.put("20000", "0").unwrap());
        let mut long = Before::default();
        for at in 0..20_000 {
            assert!(long.put(&at.to_string(), &(at + 1).to_string()).unwrap());
        }
        assert!(!long.put("20000", "0").unwrap());
        assert!(long.steps < 100_000);
    }

    /// The same as following all links each time.
    #[test]
    fn it_agrees_with_the_simple_way() {
        let mut state = 7_u64;
        let mut any = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        for _ in 0..50 {
            let (mut before, mut simple) = (Before::default(), Vec::new());
            for _ in 0..60 {
                let (first, then) = (any(12), any(12));
                let mut open = vec![then];
                let mut seen = HashSet::new();
                while let Some(one) = open.pop() {
                    if seen.insert(one) {
                        let next = simple.iter().filter(|(from, _)| *from == one);
                        open.extend(next.map(|(_, to)| *to));
                    }
                }
                let is_fine = !seen.contains(&first);
                let put = before.put(&first.to_string(), &then.to_string());
                assert_eq!(put.unwrap(), is_fine);
                if is_fine {
                    simple.push((first, then));
                }
            }
        }
    }
}
