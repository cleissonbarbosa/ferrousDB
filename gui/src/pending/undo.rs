//! What takes a step back.

use super::{RowId, Value};

/// Steps that can be taken back. The oldest are forgotten.
const MOST_STEPS: usize = 200;

#[derive(Debug)]
pub(super) enum Op {
    Edit {
        row: usize,
        column: usize,
        before: Option<Value>,
    },
    Deleted {
        row: usize,
        before: bool,
    },
    NewCell {
        index: usize,
        column: usize,
        before: Value,
    },
    Added {
        index: usize,
    },
    Removed {
        index: usize,
        cells: Vec<Value>,
    },
}

#[derive(Debug, Default)]
pub(super) struct Step(Vec<Op>);

impl Step {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn push(&mut self, op: Op) {
        self.0.push(op);
    }

    pub fn into_ops(self) -> impl DoubleEndedIterator<Item = Op> {
        self.0.into_iter()
    }

    /// The first cell the step changed and that is still there. A step that
    /// takes another back goes through it from the end.
    pub fn place(&self, backwards: bool) -> Option<(RowId, usize)> {
        let place = |op: &Op| match *op {
            Op::Edit { row, column, .. } => Some((RowId::Stored(row), column)),
            Op::Deleted { row, .. } => Some((RowId::Stored(row), 0)),
            Op::NewCell { index, column, .. } => Some((RowId::New(index), column)),
            Op::Added { index } => Some((RowId::New(index), 0)),
            Op::Removed { .. } => None,
        };
        if backwards {
            self.0.iter().rev().find_map(place)
        } else {
            self.0.iter().find_map(place)
        }
    }
}

pub(super) fn push(steps: &mut Vec<Step>, step: Step) {
    steps.push(step);
    if steps.len() > MOST_STEPS {
        steps.remove(0);
    }
}
