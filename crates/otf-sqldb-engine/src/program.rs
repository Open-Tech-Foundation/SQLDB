//! What a statement is compiled to: a flat list of instructions that work on
//! registers and cursors.

use otf_sqldb_format::PageNumber;
use otf_sqldb_syntax::Binary;

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::resolved::Comparison;
use crate::value::OwnedValue;

/// The number of a register, which holds a value.
pub(crate) type Register = u32;
/// The number of a cursor.
pub(crate) type CursorId = u32;
/// The place of an instruction.
pub(crate) type Place = u32;

/// One step. A result goes `to` a register.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Instruction {
    Constant {
        constant: u32,
        to: Register,
    },
    Integer {
        value: i64,
        to: Register,
    },
    /// From 1 on. One that was not given is `NULL`.
    Parameter {
        number: u32,
        to: Register,
    },
    Copy {
        from: Register,
        to: Register,
    },

    /// `+` and the like, and `||`.
    Calculate {
        operator: Binary,
        left: Register,
        right: Register,
        to: Register,
    },
    /// `=` and the like.
    Compare {
        operator: Binary,
        how: Comparison,
        left: Register,
        right: Register,
        to: Register,
    },
    /// `AND`, or else `OR`.
    Logic {
        and: bool,
        left: Register,
        right: Register,
        to: Register,
    },
    Not {
        value: Register,
        to: Register,
    },
    BitNot {
        value: Register,
        to: Register,
    },
    Minus {
        value: Register,
        to: Register,
    },
    IsNull {
        value: Register,
        negated: bool,
        to: Register,
    },
    /// Whether it is as true as `truth` says. `NULL` is neither.
    IsTruth {
        value: Register,
        truth: bool,
        negated: bool,
        to: Register,
    },
    Cast {
        value: Register,
        affinity: Affinity,
    },
    /// Changes a value as a column would.
    Convert {
        value: Register,
        affinity: Affinity,
    },
    /// Calls a function with the `count` registers from `first` on.
    Call {
        function: Builtin,
        first: Register,
        count: u32,
        to: Register,
    },

    Jump {
        at: Place,
    },
    JumpIfNull {
        value: Register,
        at: Place,
    },
    /// Goes on only with a value that is true.
    JumpUnless {
        value: Register,
        at: Place,
    },
    JumpIf {
        value: Register,
        at: Place,
    },
    /// If the value alone decides `AND` or `OR`, makes it the result and jumps.
    Decide {
        and: bool,
        value: Register,
        at: Place,
    },

    /// Goes on at `at`, until `Return`.
    Enter {
        at: Place,
    },
    Return,

    /// Opens a cursor on a tree, one of rows by number or one of keys.
    Open {
        cursor: CursorId,
        root: PageNumber,
        keyed: bool,
    },
    /// Moves to the first row. Jumps if there is none.
    First {
        cursor: CursorId,
        at: Place,
    },
    /// Moves to the next row. Jumps if there is one.
    Next {
        cursor: CursorId,
        at: Place,
    },
    /// A value of the current row, or if its record is too short a constant.
    Column {
        cursor: CursorId,
        place: u32,
        missing: u32,
        to: Register,
    },
    Rowid {
        cursor: CursorId,
        to: Register,
    },
    /// Makes registers `NULL`: those of a list in the program.
    Clear {
        list: u32,
    },

    /// Fails unless the value is a whole number, and makes it one.
    WholeNumber {
        value: Register,
    },
    /// Takes one from a number above 0, and jumps.
    Skip {
        value: Register,
        at: Place,
    },
    /// Takes one from a number above 0, and jumps if none is left.
    Count {
        value: Register,
        at: Place,
    },

    /// Gives the host the row in the result registers.
    Row,
    Halt,
}

/// A function the machine calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Builtin {
    /// Of a pattern, a text, and perhaps an escape.
    Like,
    Glob,
    TypeOf,
}

/// A compiled statement. It can run many times, against the schema it was compiled
/// for.
#[derive(Debug, Clone, Default)]
pub struct Program {
    pub(crate) code: Vec<Instruction>,
    pub(crate) constants: Vec<OwnedValue>,
    /// For [`Instruction::Clear`].
    pub(crate) lists: Vec<Vec<Register>>,
    pub(crate) registers: u32,
    pub(crate) cursors: u32,
    /// The registers of a row of the result.
    pub(crate) first: Register,
    pub(crate) columns: Vec<Box<str>>,
}

impl Program {
    /// The names of the columns of its result.
    #[must_use]
    pub fn columns(&self) -> &[Box<str>] {
        &self.columns
    }

    /// Checks that no instruction can use what the program does not have, so that
    /// the machine need not trust the compiler.
    pub(crate) fn verify(&self) -> Result<()> {
        let wrong = |place: usize| {
            let what = format!("instruction {place} of {}", self.code.len());
            Err(ErrorKind::Internal(what).into())
        };
        let register = |register: &Register| *register < self.registers;
        let cursor = |cursor: &CursorId| *cursor < self.cursors;
        let constant = |constant: &u32| (*constant as usize) < self.constants.len();
        let place = |place: &Place| (*place as usize) < self.code.len();
        let range = |first: &Register, count: usize| {
            u64::from(*first).saturating_add(count as u64) <= u64::from(self.registers)
        };
        for (at, instruction) in self.code.iter().enumerate() {
            use Instruction as I;
            let right = match instruction {
                I::Constant { constant: id, to } => constant(id) && register(to),
                I::Integer { value: _, to } | I::Parameter { number: _, to } => register(to),
                I::Copy { from, to } => register(from) && register(to),
                I::Calculate {
                    operator,
                    left,
                    right,
                    to,
                } => calculates(*operator) && register(left) && register(right) && register(to),
                I::Compare {
                    operator,
                    how: _,
                    left,
                    right,
                    to,
                } => compares(*operator) && register(left) && register(right) && register(to),
                I::Logic {
                    and: _,
                    left,
                    right,
                    to,
                } => register(left) && register(right) && register(to),
                I::Not { value, to }
                | I::BitNot { value, to }
                | I::Minus { value, to }
                | I::IsNull {
                    value,
                    negated: _,
                    to,
                }
                | I::IsTruth {
                    value,
                    truth: _,
                    negated: _,
                    to,
                } => register(value) && register(to),
                I::Cast { value, affinity: _ }
                | I::Convert { value, affinity: _ }
                | I::WholeNumber { value } => register(value),
                I::Call {
                    function,
                    first,
                    count,
                    to,
                } => {
                    let takes = match function {
                        Builtin::Like => 2..=3,
                        Builtin::Glob => 2..=2,
                        Builtin::TypeOf => 1..=1,
                    };
                    takes.contains(count) && range(first, *count as usize) && register(to)
                }
                I::Jump { at } | I::Enter { at } => place(at),
                I::JumpIfNull { value, at }
                | I::JumpUnless { value, at }
                | I::JumpIf { value, at }
                | I::Decide { and: _, value, at }
                | I::Skip { value, at }
                | I::Count { value, at } => register(value) && place(at),
                I::Open {
                    cursor: id,
                    root: _,
                    keyed: _,
                } => cursor(id),
                I::First { cursor: id, at } | I::Next { cursor: id, at } => cursor(id) && place(at),
                I::Column {
                    cursor: id,
                    place: _,
                    missing,
                    to,
                } => cursor(id) && constant(missing) && register(to),
                I::Rowid { cursor: id, to } => cursor(id) && register(to),
                I::Clear { list } => {
                    let list = self.lists.get(*list as usize);
                    list.is_some_and(|list| list.iter().all(register))
                }
                I::Return | I::Row | I::Halt => true,
            };
            if !right {
                return wrong(at);
            }
        }
        let ends = matches!(
            self.code.last(),
            Some(Instruction::Halt | Instruction::Return | Instruction::Jump { .. })
        );
        if ends && range(&self.first, self.columns.len()) {
            Ok(())
        } else {
            wrong(self.code.len())
        }
    }
}

pub(crate) fn calculates(operator: Binary) -> bool {
    use Binary as B;
    matches!(
        operator,
        B::BitAnd
            | B::BitOr
            | B::ShiftLeft
            | B::ShiftRight
            | B::Add
            | B::Subtract
            | B::Multiply
            | B::Divide
            | B::Remainder
            | B::Concat
    )
}

pub(crate) fn compares(operator: Binary) -> bool {
    use Binary as B;
    matches!(
        operator,
        B::Equal
            | B::NotEqual
            | B::Is
            | B::IsNot
            | B::Less
            | B::LessEqual
            | B::Greater
            | B::GreaterEqual
    )
}

impl Instruction {
    /// Where it can jump.
    pub(crate) fn target(&mut self) -> Option<&mut Place> {
        use Instruction as I;
        match self {
            I::Jump { at }
            | I::Enter { at }
            | I::JumpIfNull { at, .. }
            | I::JumpUnless { at, .. }
            | I::JumpIf { at, .. }
            | I::Decide { at, .. }
            | I::Skip { at, .. }
            | I::Count { at, .. }
            | I::First { at, .. }
            | I::Next { at, .. } => Some(at),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(code: &[Instruction]) -> Program {
        Program {
            code: code.to_vec(),
            constants: vec![OwnedValue::Null],
            lists: vec![vec![0, 1], vec![2]],
            registers: 2,
            cursors: 1,
            first: 1,
            columns: vec!["a".into()],
        }
    }

    #[test]
    fn a_program_uses_only_what_it_has() {
        use Instruction as I;
        let right = [
            I::Constant { constant: 0, to: 1 },
            I::Clear { list: 0 },
            I::Call {
                function: Builtin::Glob,
                first: 0,
                count: 2,
                to: 0,
            },
            I::Column {
                cursor: 0,
                place: 9,
                missing: 0,
                to: 1,
            },
            I::First { cursor: 0, at: 5 },
        ];
        for instruction in right {
            program(&[I::Row, I::Row, I::Row, I::Row, instruction, I::Halt])
                .verify()
                .unwrap();
        }
        let wrong = [
            I::Constant { constant: 1, to: 1 },
            I::Constant { constant: 0, to: 2 },
            I::Copy { from: 2, to: 0 },
            I::Calculate {
                operator: Binary::Equal,
                left: 0,
                right: 0,
                to: 0,
            },
            I::Compare {
                operator: Binary::Add,
                how: crate::value::PLAIN,
                left: 0,
                right: 0,
                to: 0,
            },
            I::Call {
                function: Builtin::Glob,
                first: 1,
                count: 2,
                to: 0,
            },
            I::Call {
                function: Builtin::Glob,
                first: 0,
                count: 1,
                to: 0,
            },
            I::Call {
                function: Builtin::TypeOf,
                first: u32::MAX,
                count: 1,
                to: 0,
            },
            I::Jump { at: 2 },
            I::Count { value: 2, at: 0 },
            I::Clear { list: 1 },
            I::Clear { list: 2 },
            I::Open {
                cursor: 1,
                root: PageNumber::MIN,
                keyed: false,
            },
            I::Next { cursor: 1, at: 0 },
            I::Next { cursor: 0, at: 2 },
            I::Column {
                cursor: 0,
                place: 0,
                missing: 1,
                to: 0,
            },
        ];
        for instruction in wrong {
            let error = program(&[instruction, I::Halt]).verify().unwrap_err();
            assert!(
                matches!(error.kind, ErrorKind::Internal(_)),
                "{instruction:?}"
            );
        }
        // The end is never run past, and the result is there.
        program(&[]).verify().unwrap_err();
        program(&[I::Halt, I::Row]).verify().unwrap_err();
        let wide = Program {
            first: 2,
            ..program(&[I::Halt])
        };
        wide.verify().unwrap_err();
    }
}
