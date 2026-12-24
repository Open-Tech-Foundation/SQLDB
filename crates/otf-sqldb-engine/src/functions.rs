//! The built-in functions: their names, how many arguments they take, and what
//! kind they are.

use crate::aggregate;
use crate::program::Builtin;
use crate::table::same_name;

/// What a function works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionKind {
    /// Its arguments.
    Scalar,
    /// All rows of a group, or of a window.
    Aggregate,
    /// The rows of a window only.
    Window,
}

/// A built-in function.
#[derive(Debug, PartialEq, Eq)]
pub struct Function {
    /// Its name, in lower case.
    pub name: &'static str,
    /// The fewest arguments it takes.
    pub least: usize,
    /// The most, if there is a limit of its own.
    pub most: Option<usize>,
    /// What it works on.
    pub kind: FunctionKind,
    /// Whether equal arguments always give equal results. `date()` and the like do,
    /// unless they are asked for the time now. Where that must not be, it is an error
    /// when they run.
    pub deterministic: bool,
}

const fn define(
    name: &'static str,
    least: usize,
    most: Option<usize>,
    kind: FunctionKind,
) -> Function {
    Function {
        name,
        least,
        most,
        kind,
        deterministic: true,
    }
}

/// Of so many arguments to so many.
const fn scalar(name: &'static str, least: usize, most: usize) -> Function {
    define(name, least, Some(most), FunctionKind::Scalar)
}

const fn any(name: &'static str, least: usize) -> Function {
    define(name, least, None, FunctionKind::Scalar)
}

const fn aggregate(name: &'static str, least: usize, most: usize) -> Function {
    define(name, least, Some(most), FunctionKind::Aggregate)
}

const fn window(name: &'static str, least: usize, most: usize) -> Function {
    define(name, least, Some(most), FunctionKind::Window)
}

const fn varying(function: Function) -> Function {
    Function {
        deterministic: false,
        ..function
    }
}

/// All of them, by name. `max` and `min` are there twice.
static FUNCTIONS: &[Function] = &[
    scalar("->", 2, 2),
    scalar("->>", 2, 2),
    scalar("abs", 1, 1),
    scalar("acos", 1, 1),
    scalar("acosh", 1, 1),
    scalar("asin", 1, 1),
    scalar("asinh", 1, 1),
    scalar("atan", 1, 1),
    scalar("atan2", 2, 2),
    scalar("atanh", 1, 1),
    aggregate("avg", 1, 1),
    scalar("ceil", 1, 1),
    scalar("ceiling", 1, 1),
    varying(scalar("changes", 0, 0)),
    any("char", 0),
    any("coalesce", 2),
    any("concat", 1),
    any("concat_ws", 2),
    scalar("cos", 1, 1),
    scalar("cosh", 1, 1),
    aggregate("count", 0, 1),
    window("cume_dist", 0, 0),
    any("date", 0),
    any("datetime", 0),
    scalar("degrees", 1, 1),
    window("dense_rank", 0, 0),
    scalar("exp", 1, 1),
    window("first_value", 1, 1),
    scalar("floor", 1, 1),
    any("format", 0),
    scalar("glob", 2, 2),
    aggregate("group_concat", 1, 2),
    scalar("hex", 1, 1),
    any("if", 2),
    scalar("ifnull", 2, 2),
    any("iif", 2),
    scalar("instr", 2, 2),
    scalar("json", 1, 1),
    any("json_array", 0),
    any("json_array_insert", 0),
    scalar("json_array_length", 1, 2),
    scalar("json_error_position", 1, 1),
    any("json_extract", 0),
    aggregate("json_group_array", 1, 1),
    aggregate("json_group_object", 2, 2),
    any("json_insert", 0),
    any("json_object", 0),
    scalar("json_patch", 2, 2),
    scalar("json_pretty", 1, 2),
    scalar("json_quote", 1, 1),
    any("json_remove", 0),
    any("json_replace", 0),
    any("json_set", 0),
    scalar("json_type", 1, 2),
    scalar("json_valid", 1, 2),
    scalar("jsonb", 1, 1),
    any("jsonb_array", 0),
    any("jsonb_array_insert", 0),
    any("jsonb_extract", 0),
    aggregate("jsonb_group_array", 1, 1),
    aggregate("jsonb_group_object", 2, 2),
    any("jsonb_insert", 0),
    any("jsonb_object", 0),
    scalar("jsonb_patch", 2, 2),
    any("jsonb_remove", 0),
    any("jsonb_replace", 0),
    any("jsonb_set", 0),
    any("julianday", 0),
    window("lag", 1, 3),
    varying(scalar("last_insert_rowid", 0, 0)),
    window("last_value", 1, 1),
    window("lead", 1, 3),
    scalar("length", 1, 1),
    scalar("like", 2, 3),
    scalar("likelihood", 2, 2),
    scalar("likely", 1, 1),
    scalar("ln", 1, 1),
    scalar("log", 1, 2),
    scalar("log10", 1, 1),
    scalar("log2", 1, 1),
    scalar("lower", 1, 1),
    scalar("ltrim", 1, 2),
    aggregate("max", 1, 1),
    any("max", 2),
    aggregate("min", 1, 1),
    any("min", 2),
    scalar("mod", 2, 2),
    window("nth_value", 2, 2),
    window("ntile", 1, 1),
    scalar("nullif", 2, 2),
    scalar("octet_length", 1, 1),
    window("percent_rank", 0, 0),
    scalar("pi", 0, 0),
    scalar("pow", 2, 2),
    scalar("power", 2, 2),
    any("printf", 0),
    scalar("quote", 1, 1),
    scalar("radians", 1, 1),
    varying(scalar("random", 0, 0)),
    varying(scalar("randomblob", 1, 1)),
    window("rank", 0, 0),
    scalar("replace", 3, 3),
    scalar("round", 1, 2),
    window("row_number", 0, 0),
    scalar("rtrim", 1, 2),
    scalar("sign", 1, 1),
    scalar("sin", 1, 1),
    scalar("sinh", 1, 1),
    varying(scalar("sqldb_version", 0, 0)),
    varying(scalar("sqlite_version", 0, 0)),
    scalar("sqrt", 1, 1),
    any("strftime", 0),
    aggregate("string_agg", 2, 2),
    scalar("substr", 2, 3),
    scalar("substring", 2, 3),
    aggregate("sum", 1, 1),
    scalar("tan", 1, 1),
    scalar("tanh", 1, 1),
    any("time", 0),
    scalar("timediff", 2, 2),
    aggregate("total", 1, 1),
    varying(scalar("total_changes", 0, 0)),
    scalar("trim", 1, 2),
    scalar("trunc", 1, 1),
    scalar("typeof", 1, 1),
    scalar("unhex", 1, 2),
    scalar("unicode", 1, 1),
    scalar("unistr", 1, 1),
    scalar("unistr_quote", 1, 1),
    any("unixepoch", 0),
    scalar("unlikely", 1, 1),
    scalar("upper", 1, 1),
    scalar("zeroblob", 1, 1),
];

/// What looking for a function finds.
pub(crate) enum Found {
    Function(&'static Function),
    /// It takes another number of arguments.
    OtherArguments,
    Nothing,
}

/// The function of that name for so many arguments.
pub(crate) fn find(name: &str, arguments: usize) -> Found {
    let order = |function: &Function| {
        let name = name.bytes().map(|byte| byte.to_ascii_lowercase());
        function.name.bytes().cmp(name)
    };
    let from = FUNCTIONS.partition_point(|function| order(function).is_lt());
    let mut found = Found::Nothing;
    for function in FUNCTIONS.get(from..).unwrap_or_default() {
        if !same_name(function.name, name) {
            break;
        }
        if arguments >= function.least && function.most.is_none_or(|most| arguments <= most) {
            return Found::Function(function);
        }
        found = Found::OtherArguments;
    }
    found
}

impl Function {
    /// All built-in functions, by name.
    #[must_use]
    pub fn all() -> &'static [Self] {
        FUNCTIONS
    }
}

/// Those that run, as others are known but still to come.
pub(crate) fn supported() -> impl Iterator<Item = &'static Function> {
    // The compiler writes these out.
    let written = |name| {
        matches!(
            name,
            "coalesce" | "ifnull" | "if" | "iif" | "nullif" | "likely" | "unlikely" | "likelihood"
        )
    };
    FUNCTIONS
        .iter()
        .filter(move |function| match function.kind {
            FunctionKind::Scalar => Builtin::of(function.name).is_some() || written(function.name),
            FunctionKind::Aggregate => aggregate::Function::named(function.name).is_some(),
            FunctionKind::Window => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::Builtin;

    /// The machine takes the same numbers of arguments, and there are no more of them.
    #[test]
    fn the_machine_has_them_as_they_are_here() {
        for (name, builtin) in Builtin::ALL {
            assert_eq!(Builtin::of(name), Some(*builtin));
            let takes = builtin.takes();
            let own = |own: &&Function| {
                let count = |count: usize| u32::try_from(count).unwrap();
                let most = own.most.map_or(u32::MAX, count);
                own.name == *name && takes == (count(own.least)..=most)
            };
            assert!(FUNCTIONS.iter().any(|function| own(&function)), "{name}");
        }
    }

    #[test]
    fn functions_are_in_the_order_they_are_searched() {
        for pair in FUNCTIONS.windows(2) {
            assert!(pair[0].name <= pair[1].name, "{}", pair[1].name);
        }
        for function in FUNCTIONS {
            let found = find(&function.name.to_uppercase(), function.least);
            assert!(matches!(found, Found::Function(f) if f == function));
        }
    }

    #[test]
    fn the_number_of_arguments_decides() {
        let kind = |name, arguments| match find(name, arguments) {
            Found::Function(function) => Some(function.kind),
            _ => None,
        };
        assert_eq!(kind("max", 1), Some(FunctionKind::Aggregate));
        assert_eq!(kind("max", 2), Some(FunctionKind::Scalar));
        assert_eq!(kind("max", 200), Some(FunctionKind::Scalar));
        assert!(matches!(find("max", 0), Found::OtherArguments));
        assert!(matches!(find("trim", 3), Found::OtherArguments));
        assert!(matches!(find("load_extension", 1), Found::Nothing));
        assert!(matches!(find("", 1), Found::Nothing));
        assert!(matches!(find("zzz", 1), Found::Nothing));
    }
}
