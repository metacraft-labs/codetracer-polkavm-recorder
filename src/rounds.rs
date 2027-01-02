//! The rounds of a function's loops.
//!
//! A variable that a loop declares is a new one in each round, in the place of
//! the last round's. One declared before the loop stays. The debug info says
//! in which block a variable is declared, but not in which loop: a block can
//! have gaps in the middle of a loop, and parts far away from it, because the
//! compiler puts code where it likes. So neither the order of addresses nor a
//! block's first address tells them apart. What tells them apart is when they
//! are stored: what a variable holds as the loop is entered isn't of a round.
//!
//! The compiler makes loops too, to fill an array with one value. There the
//! array can be declared before, and isn't stored yet. Such a loop is all at
//! one place of the source, where no variable can be declared and stored.

use std::collections::HashMap;
use std::path::Path;

/// A file, a line and a column.
pub type Position<'a> = (&'a Path, u32, Option<u32>);

/// An instruction of the present round, and the step at which it ran.
struct Passed<'a> {
    pc: u32,
    step: u64,
    position: Option<Position<'a>>,
    /// If a loop can begin here: for each variable, how it was then.
    variables: Option<Vec<Variable>>,
}

#[derive(Clone, Copy)]
struct Variable {
    is_stored: bool,
    /// The instruction before is in its block too.
    is_declared: bool,
}

/// One call of a function, as far as its loops are concerned.
#[derive(Default)]
pub struct Rounds<'a> {
    /// The instructions that led here, without the rounds that are over: each
    /// is there once.
    path: Vec<Passed<'a>>,
    index: HashMap<u32, usize>,
    step: u64,
    /// For each variable, the last step in its block.
    in_block: Vec<u64>,
    /// For each variable, the number of the last store that doesn't count.
    since: Vec<u64>,
}

impl<'a> Rounds<'a> {
    /// The store up to which none counts for a variable.
    pub fn since(&self, variable: usize) -> u64 {
        self.since.get(variable).copied().unwrap_or(0)
    }

    /// The instruction at `pc` is about to run, after store number `now`.
    /// `is_in_block` and `is_stored` are asked about each of `variables`, the
    /// second with the number of the store up to which none counts.
    pub fn step(
        &mut self,
        (pc, position): (u32, Option<Position<'a>>),
        now: u64,
        variables: usize,
        is_target: bool,
        is_in_block: impl Fn(usize) -> bool,
        mut is_stored: impl FnMut(usize, u64) -> bool,
    ) {
        // An instruction can be reported twice before it runs.
        if self.path.last().is_some_and(|last| last.pc == pc) {
            return;
        }
        self.step += 1;
        self.in_block.resize(variables, 0);
        self.since.resize(variables, 0);
        if let Some(&first) = self.index.get(&pc) {
            // It ran before in the present round of everything around: a loop
            // that begins here goes round.
            let begin = self.path[first].position;
            let mut is_one_place = begin.is_some();
            for passed in self.path.drain(first + 1..) {
                is_one_place &= passed.position == begin;
                self.index.remove(&passed.pc);
            }
            let Passed {
                step, variables, ..
            } = &self.path[first];
            for (variable, in_block) in self.in_block.iter().enumerate() {
                let stays = variables.as_ref().is_some_and(|before| {
                    before[variable].is_stored || is_one_place && before[variable].is_declared
                });
                if *in_block >= *step && !stays {
                    self.since[variable] = now;
                }
            }
        } else {
            let step = self.step;
            let variables = is_target.then(|| {
                (0..variables)
                    .map(|variable| Variable {
                        is_stored: is_stored(variable, self.since[variable]),
                        is_declared: step > 1
                            && self.in_block[variable] + 1 == step
                            && is_in_block(variable),
                    })
                    .collect()
            });
            self.index.insert(pc, self.path.len());
            self.path.push(Passed {
                pc,
                step,
                position,
                variables,
            });
        }
        for (variable, last) in self.in_block.iter_mut().enumerate() {
            if is_in_block(variable) {
                *last = self.step;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call with one variable: for each step the instruction, whether it is
    /// in the variable's block, and whether it stores the variable. What is
    /// shown at each step. Each instruction from 50 on is at line 50, and the
    /// others have a line each.
    fn shown(steps: &[(u32, bool, bool)]) -> Vec<bool> {
        let (mut rounds, mut stored, mut now) = (Rounds::default(), 0, 0);
        let mut shown = Vec::new();
        for &(pc, is_in_block, stores) in steps {
            let at = (pc, Some((Path::new("a.rs"), pc.min(50), None)));
            rounds.step(at, now, 1, true, |_| is_in_block, |_, since| stored > since);
            shown.push(is_in_block && stored > rounds.since(0));
            if stores {
                now += 1;
                stored = now;
            }
        }
        shown
    }

    const NO: bool = false;
    const YES: bool = true;

    #[test]
    fn what_a_loop_declares_is_new_in_each_round() {
        // The jump back from 3 to 1 stays in the block.
        let round = [(1, YES, NO), (2, YES, YES), (3, YES, NO)];
        assert_eq!(shown(&[round, round].concat()), [NO, NO, YES, NO, NO, YES]);
        // A part of the block is before the loop, and nothing is stored there.
        let steps = [&[(9, YES, NO)], &round[..], &round[..]].concat();
        assert_eq!(shown(&steps), [NO, NO, NO, YES, NO, NO, YES]);
    }

    #[test]
    fn what_is_stored_before_a_loop_stays() {
        // The loop's first instruction isn't in the block.
        let round = [(2, NO, NO), (3, YES, NO), (4, YES, NO)];
        let steps = [&[(1, NO, YES)], &round[..], &round[..]].concat();
        assert_eq!(shown(&steps), [NO, NO, YES, YES, NO, YES, YES]);
        // It is stored again in each round.
        let round = [(2, YES, NO), (3, YES, YES)];
        let steps = [&[(1, NO, YES)], &round[..], &round[..]].concat();
        assert_eq!(shown(&steps), [NO, YES, YES, YES, YES]);
    }

    #[test]
    fn a_loop_that_stores_a_later_block_s_variable_does_not_forget_it() {
        let fill = [(1, NO, YES), (2, NO, NO)];
        let after = [(3, YES, NO), (4, YES, NO)];
        let round = [&fill[..], &fill[..], &after[..]].concat();
        // And around both is another loop.
        let steps = [&[(0, NO, NO)], &round[..], &[(0, NO, NO)], &round[..]].concat();
        let once = [NO, NO, NO, NO, NO, YES, YES];
        assert_eq!(shown(&steps), [once, once].concat());
    }

    #[test]
    fn a_loop_that_is_entered_again_begins_anew() {
        let inner = [(1, YES, NO), (2, YES, YES), (3, YES, NO)];
        let outer = [&[(0, NO, NO)], &inner[..], &inner[..]].concat();
        let once = [NO, NO, NO, YES, NO, NO, YES];
        assert_eq!(
            shown(&[&outer[..], &outer[..]].concat()),
            [once, once].concat()
        );
    }

    #[test]
    fn a_loop_at_one_place_fills_a_variable_declared_before_it() {
        // Two rounds store it completely: the first one's store still counts.
        let fill = |line: u32| {
            let round = [(line, YES, YES), (line + 1, YES, NO)];
            [&[(1, YES, NO)], &round[..], &round[..]].concat()
        };
        assert_eq!(shown(&fill(50)), [NO, NO, YES, YES, YES]);
        // The same at two places: it may be declared in the loop.
        assert_eq!(shown(&fill(40)), [NO, NO, YES, NO, YES]);
        // It isn't declared before.
        assert_eq!(shown(&fill(50)[1..]), [NO, YES, NO, YES]);
    }

    #[test]
    fn a_step_reported_twice_is_no_round() {
        let steps = [(1, YES, YES), (2, YES, NO), (2, YES, NO)];
        assert_eq!(shown(&steps), [NO, YES, YES]);
    }
}
