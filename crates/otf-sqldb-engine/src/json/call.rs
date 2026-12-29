//! The functions of JSON.
use super::edit::{Edit, node};
use super::{Json, Kind, Wrong, put_text};
use crate::error::{Error, ErrorKind, Result, invalid};
use crate::pattern::before_nul;
use crate::program::Builtin;
use crate::value::OwnedValue;

/// An argument: a value, and whether it is JSON that a function made. A text that is not
/// is a text also if it looks like JSON.
#[derive(Debug, Clone)]
pub(crate) struct Given {
    pub value: OwnedValue,
    pub json: bool,
}

/// What a function may use.
pub(crate) struct Work<'w> {
    /// The most bytes of a value.
    pub most: usize,
    /// How much memory is left.
    pub memory: usize,
    /// Hears of the work, in bytes.
    pub tick: &'w mut dyn FnMut(usize) -> Result<()>,
}

/// What is wrong with JSON, as SQLite says it.
pub(crate) fn error(wrong: Wrong, path: &[u8]) -> Error {
    let quoted = || String::from_utf8_lossy(path).replace('\'', "''");
    match wrong {
        Wrong::Malformed => invalid("malformed JSON"),
        Wrong::Path => invalid(format!("bad JSON path: '{}'", quoted())),
        Wrong::NotElement => invalid(format!("not an array element: '{}'", quoted())),
        Wrong::Blob => invalid("JSON cannot hold BLOB values"),
        Wrong::Large => ErrorKind::Limit("memory").into(),
    }
}

fn plain(wrong: Wrong) -> Error {
    error(wrong, b"")
}

/// Whether a blob seems to be JSONB, by its first element, as SQLite looks at it.
fn seems_binary(blob: &[u8]) -> bool {
    let json = Json(blob.to_vec());
    let root = json.element(0).filter(|root| root.end == blob.len());
    root.is_some_and(|root| {
        let size = root.end.saturating_sub(root.first);
        let text = matches!(blob.first(), Some(b'{' | b'[' | b'0'..=b'9'));
        (root.kind > Kind::False || size == 0) && (size > 7 || !text || json.fault().is_none())
    })
}

impl Work<'_> {
    /// JSON that is given as a text, or as JSONB. `None` for `NULL`.
    fn json(&mut self, value: &OwnedValue) -> Result<Option<Json>> {
        if *value == OwnedValue::Null {
            return Ok(None);
        }
        (self.tick)(value.size())?;
        if let OwnedValue::Blob(blob) = value
            && let Some(json) = Json::from_blob(blob)
        {
            return Ok(Some(json));
        }
        // A blob can also be the text of JSON, as in SQLite.
        let text = value.clone().into_bytes();
        Json::parse(&text, self.memory).map_err(plain).map(Some)
    }

    fn fits(&self, size: usize) -> Result<()> {
        if size > self.most {
            return Err(ErrorKind::Limit("the bytes of a value").into());
        }
        Ok(())
    }

    /// JSON as a result: its text, or as JSONB.
    fn whole(&mut self, json: Json, binary: bool) -> Result<Given> {
        if binary {
            self.fits(json.size())?;
            return Ok(sql(OwnedValue::Blob(json.0.into())));
        }
        let text = json.there(0).and_then(|root| json.written(root));
        self.made(text.map_err(plain)?, false)
    }

    /// The same for what was put together from more than one, which can be too deep now.
    fn changed(&mut self, json: Json, binary: bool) -> Result<Given> {
        (self.tick)(json.size())?;
        match json.fault() {
            None => self.whole(json, binary),
            Some(_) => Err(plain(Wrong::Malformed)),
        }
    }

    /// The text of JSON as a result.
    fn made(&mut self, text: Vec<u8>, binary: bool) -> Result<Given> {
        self.fits(text.len())?;
        (self.tick)(text.len())?;
        if binary {
            let json = Json::parse(&text, self.memory).map_err(plain)?;
            return self.whole(json, true);
        }
        Ok(Given {
            value: OwnedValue::Text(text.into()),
            json: true,
        })
    }

    /// A value as JSONB.
    fn element(&mut self, given: &Given) -> Result<Vec<u8>> {
        let made = match &given.value {
            OwnedValue::Null => node(Kind::Null, b""),
            OwnedValue::Integer(_) => node(Kind::Integer, &given.value.clone().into_bytes()),
            OwnedValue::Real(real) if real.is_infinite() => {
                let sign: &[u8] = if *real < 0.0 { b"-9e999" } else { b"9e999" };
                node(Kind::Real, sign)
            }
            OwnedValue::Real(_) => node(Kind::Real, &given.value.clone().into_bytes()),
            OwnedValue::Text(text) if !given.json => node(Kind::TextRaw, text),
            OwnedValue::Text(text) => Json::parse(text, self.memory).map(|json| json.0),
            OwnedValue::Blob(blob) => {
                let json = Json::from_blob(blob).ok_or(Wrong::Blob);
                json.map(|json| json.0)
            }
        };
        made.map_err(plain)
    }

    /// Changes JSON at each of some paths. A path that is `NULL` changes nothing.
    fn edited(
        &mut self,
        arguments: &[Given],
        how: Edit,
        name: &str,
        binary: bool,
    ) -> Result<Given> {
        let null = Ok(sql(OwnedValue::Null));
        let [json, changes @ ..] = arguments else {
            return null;
        };
        let (changes, []) = changes.as_chunks::<2>() else {
            let why = format!("json_{name}() needs an odd number of arguments");
            return Err(invalid(why));
        };
        let Some(mut json) = self.json(&json.value)? else {
            return null;
        };
        for [path, value] in changes {
            let Some(path) = text(&path.value) else {
                continue;
            };
            if !path.starts_with(b"$") {
                return Err(error(Wrong::Path, &path));
            }
            let value = self.element(value)?;
            (self.tick)(json.size().saturating_add(value.len()))?;
            let wrong = |wrong| error(wrong, &path);
            json = json.edit(&path, how, &value).map_err(wrong)?;
            self.fits(json.size())?;
        }
        self.changed(json, binary)
    }

    /// `json_extract()`, `->` and `->>`.
    fn extracted(&mut self, arguments: &[Given], how: Extract) -> Result<Given> {
        let null = Ok(sql(OwnedValue::Null));
        let [json, paths @ ..] = arguments else {
            return null;
        };
        if paths.is_empty() {
            return null;
        }
        let Some(json) = self.json(&json.value)? else {
            return null;
        };
        let mut all = vec![b'['];
        for path in paths {
            let Some(given) = text(&path.value) else {
                return null;
            };
            let short = matches!(how, Extract::Json | Extract::Sql);
            let path = if short && !given.starts_with(b"$") {
                abbreviated(&given, matches!(path.value, OwnedValue::Integer(_)))
            } else {
                given.clone()
            };
            (self.tick)(json.size())?;
            let found = json.find(&path).map_err(|wrong| error(wrong, &given))?;
            let own = found.map(|(found, _)| found.own);
            if paths.len() > 1 {
                if all.len() > 1 {
                    all.push(b',');
                }
                match own {
                    Some(own) => all.extend(json.written(own).map_err(plain)?),
                    None => all.extend(b"null"),
                }
                self.fits(all.len())?;
                continue;
            }
            let Some(own) = own else {
                return null;
            };
            if how == Extract::Json {
                return self.made(json.written(own).map_err(plain)?, false);
            }
            if own.kind.has_elements() {
                if how == Extract::Binary {
                    let bytes = json.0.get(own.at..own.end).unwrap_or_default();
                    return Ok(sql(OwnedValue::Blob(bytes.into())));
                }
                let made = self.made(json.written(own).map_err(plain)?, false)?;
                return Ok(Given {
                    json: how == Extract::Plain,
                    ..made
                });
            }
            return json.value(own).map(sql).map_err(plain);
        }
        all.push(b']');
        self.made(all, how == Extract::Binary)
    }

    /// The value that JSON has at a path, or itself.
    fn found(&mut self, arguments: &[Given]) -> Result<Option<(Json, super::Element)>> {
        let [json, paths @ ..] = arguments else {
            return Ok(None);
        };
        let Some(json) = self.json(&json.value)? else {
            return Ok(None);
        };
        let path = match paths.first() {
            None => b"$".to_vec(),
            Some(path) => match text(&path.value) {
                Some(path) => path,
                None => return Ok(None),
            },
        };
        let found = json.find(&path).map_err(|wrong| error(wrong, &path))?;
        Ok(found.map(|(found, _)| (json, found.own)))
    }

    /// Whether something is JSON, in a sense that `flags` say: 1 for JSON, 2 for JSON5, 4
    /// for what seems to be JSONB, 8 for what is.
    fn valid(&mut self, value: &OwnedValue, flags: Option<&OwnedValue>) -> Result<OwnedValue> {
        let flags = flags.map_or(1, OwnedValue::integer);
        if !(1..=15).contains(&flags) {
            let why = "FLAGS parameter to json_valid() must be between 1 and 15";
            return Err(invalid(why));
        }
        (self.tick)(value.size())?;
        let has = |flag: i64| flags & flag != 0;
        let valid = match value {
            OwnedValue::Null => return Ok(OwnedValue::Null),
            OwnedValue::Blob(blob) if seems_binary(blob) => {
                has(4) || (has(8) && Json::from_blob(blob).is_some())
            }
            _ if !has(3) => false,
            value => match Json::read(&value.clone().into_bytes(), self.memory) {
                Ok((_, five)) => has(2) || !five,
                Err((Wrong::Large, _)) => return Err(plain(Wrong::Large)),
                Err(_) => false,
            },
        };
        Ok(OwnedValue::Integer(valid.into()))
    }

    /// Where the first thing is that is not JSON5, or not JSONB: its character or its
    /// byte, from 1. 0 if there is none.
    fn error_position(&mut self, value: &OwnedValue) -> Result<OwnedValue> {
        (self.tick)(value.size())?;
        let place = match value {
            OwnedValue::Null => return Ok(OwnedValue::Null),
            OwnedValue::Blob(blob) if seems_binary(blob) => {
                let place = Json(blob.to_vec()).fault();
                place.map_or(0, |place| place.saturating_add(1))
            }
            value => {
                let text = value.clone().into_bytes();
                match Json::read(&text, self.memory) {
                    Ok(_) => 0,
                    Err((Wrong::Large, _)) => return Err(plain(Wrong::Large)),
                    Err((_, place)) => {
                        let before = text.get(..place).unwrap_or(&text);
                        let characters = before.iter().filter(|byte| **byte & 0xc0 != 0x80);
                        characters.count().saturating_add(1)
                    }
                }
            }
        };
        Ok(OwnedValue::Integer(
            i64::try_from(place).unwrap_or(i64::MAX),
        ))
    }
}

fn sql(value: OwnedValue) -> Given {
    Given { value, json: false }
}

/// A value as text, up to a NUL. `None` for `NULL`.
fn text(value: &OwnedValue) -> Option<Vec<u8>> {
    let null = *value == OwnedValue::Null;
    (!null).then(|| before_nul(&value.clone().into_bytes()).to_vec())
}

/// The path that a number or a label after `->` stands for.
fn abbreviated(given: &[u8], number: bool) -> Vec<u8> {
    let name = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    let parts: [&[u8]; 3] = if number {
        let end = given.starts_with(b"-");
        [if end { b"$[#" } else { b"$[" }, given, b"]"]
    } else if given.iter().all(name) {
        [b"$.", given, b""]
    } else if given.starts_with(b"[") && given.len() >= 3 && given.ends_with(b"]") {
        [b"$", given, b""]
    } else {
        [b"$.\"", given, b"\""]
    };
    parts.concat()
}

/// What is wanted of an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extract {
    /// Of `json_extract()`: JSON of an array or object, or else the value.
    Plain,
    /// The same with JSONB.
    Binary,
    /// Of `->`: always JSON.
    Json,
    /// Of `->>`: never.
    Sql,
}

/// Appends a value to the text of JSON.
fn put(out: &mut Vec<u8>, given: &Given) -> Result<()> {
    match &given.value {
        OwnedValue::Null => out.extend(b"null"),
        OwnedValue::Real(real) if real.is_infinite() => {
            out.extend(if *real < 0.0 {
                &b"-9.0e+999"[..]
            } else {
                b"9.0e+999"
            });
        }
        OwnedValue::Text(text) if !given.json => put_text(out, text, true),
        OwnedValue::Blob(blob) => {
            let json = Json::from_blob(blob).ok_or_else(|| plain(Wrong::Blob))?;
            let text = json.there(0).and_then(|root| json.written(root));
            out.extend(text.map_err(plain)?);
        }
        value => out.extend(&*value.clone().into_bytes()),
    }
    Ok(())
}

/// A value as JSON has it.
pub(crate) fn written_value(given: &Given) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    put(&mut out, given)?;
    Ok(out)
}

/// A member of an object as JSON has it. `None` if its label is `NULL`.
pub(crate) fn member(label: &OwnedValue, given: &Given) -> Result<Option<Vec<u8>>> {
    let Some(label) = text(label) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    put_text(&mut out, &label, true);
    out.push(b':');
    put(&mut out, given)?;
    Ok(Some(out))
}

/// The text of JSON that was made as JSONB.
pub(crate) fn binary(text: &[u8]) -> Result<OwnedValue> {
    // It takes no more than the text, which is there.
    let json = Json::parse(text, usize::MAX).map_err(plain)?;
    Ok(OwnedValue::Blob(json.0.into()))
}

/// Calls a function of JSON.
pub(crate) fn call(function: Builtin, arguments: &[Given], work: &mut Work<'_>) -> Result<Given> {
    use Builtin as B;
    let null = Ok(sql(OwnedValue::Null));
    let binary = matches!(
        function,
        B::Jsonb
            | B::JsonbArray
            | B::JsonbArrayInsert
            | B::JsonbExtract
            | B::JsonbInsert
            | B::JsonbObject
            | B::JsonbPatch
            | B::JsonbRemove
            | B::JsonbReplace
            | B::JsonbSet
    );
    match (function, arguments) {
        (B::Json | B::Jsonb, [json]) => match work.json(&json.value)? {
            Some(json) => work.whole(json, binary),
            None => null,
        },
        (B::JsonQuote, [value]) => work.made(written_value(value)?, false),
        (B::JsonArray | B::JsonbArray, values) => {
            let mut out = vec![b'['];
            for value in values {
                if out.len() > 1 {
                    out.push(b',');
                }
                put(&mut out, value)?;
                work.fits(out.len())?;
            }
            out.push(b']');
            work.made(out, binary)
        }
        (B::JsonObject | B::JsonbObject, values) => {
            let (members, []) = values.as_chunks::<2>() else {
                return Err(invalid(
                    "json_object() requires an even number of arguments",
                ));
            };
            let mut out = vec![b'{'];
            for [label, value] in members {
                let OwnedValue::Text(label) = &label.value else {
                    return Err(invalid("json_object() labels must be TEXT"));
                };
                if out.len() > 1 {
                    out.push(b',');
                }
                put_text(&mut out, label, true);
                out.push(b':');
                put(&mut out, value)?;
                work.fits(out.len())?;
            }
            out.push(b'}');
            work.made(out, binary)
        }
        (B::JsonInsert | B::JsonbInsert, _) => {
            work.edited(arguments, Edit::Insert, "insert", binary)
        }
        (B::JsonReplace | B::JsonbReplace, _) => {
            work.edited(arguments, Edit::Replace, "replace", binary)
        }
        (B::JsonSet | B::JsonbSet, _) => work.edited(arguments, Edit::Set, "set", binary),
        (B::JsonArrayInsert | B::JsonbArrayInsert, _) => {
            work.edited(arguments, Edit::InsertElement, "array_insert", binary)
        }
        (B::JsonRemove | B::JsonbRemove, [json, paths @ ..]) => {
            let Some(mut json) = work.json(&json.value)? else {
                return null;
            };
            for path in paths {
                let Some(path) = text(&path.value) else {
                    return null;
                };
                if path == b"$" {
                    return null;
                }
                (work.tick)(json.size())?;
                let wrong = |wrong| error(wrong, &path);
                json = json.edit(&path, Edit::Remove, b"").map_err(wrong)?;
            }
            work.whole(json, binary)
        }
        (B::JsonPatch | B::JsonbPatch, [json, by]) => {
            let Some(json) = work.json(&json.value)? else {
                return null;
            };
            let Some(by) = work.json(&by.value)? else {
                return null;
            };
            let made = json.patched(&by, plain, &mut *work.tick)?;
            work.changed(made, binary)
        }
        (B::JsonExtract, _) => work.extracted(arguments, Extract::Plain),
        (B::JsonbExtract, _) => work.extracted(arguments, Extract::Binary),
        (B::Arrow, _) => work.extracted(arguments, Extract::Json),
        (B::LongArrow, _) => work.extracted(arguments, Extract::Sql),
        (B::JsonType, _) => Ok(sql(work
            .found(arguments)?
            .map_or(OwnedValue::Null, |(_, own)| {
                OwnedValue::text(own.kind.name())
            }))),
        (B::JsonArrayLength, _) => {
            let Some((json, own)) = work.found(arguments)? else {
                return null;
            };
            let count = if own.kind == Kind::Array {
                json.count(own).map_err(plain)?
            } else {
                0
            };
            let count = i64::try_from(count).unwrap_or(i64::MAX);
            Ok(sql(OwnedValue::Integer(count)))
        }
        (B::JsonPretty, [json, indent @ ..]) => {
            let Some(json) = work.json(&json.value)? else {
                return null;
            };
            let indent = indent.first().and_then(|indent| text(&indent.value));
            let indent = indent.unwrap_or_else(|| b"    ".to_vec());
            let text = json.pretty(&indent, work.most).map_err(plain)?;
            let text = text.ok_or(ErrorKind::Limit("the bytes of a value"))?;
            Ok(sql(work.made(text, false)?.value))
        }
        (B::JsonValid, [value, flags @ ..]) => {
            let flags = flags.first().map(|flags| &flags.value);
            work.valid(&value.value, flags).map(sql)
        }
        (B::JsonErrorPosition, [value]) => work.error_position(&value.value).map(sql),
        _ => null,
    }
}
