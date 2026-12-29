//! Changes of JSON, by a path or by another JSON.
use std::ops::Range;

use super::{
    Element, Found, Json, Kind, Place, Result, Step, Wrong, is_text, put_header, step, unescaped,
};

/// What to do with what a path leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Edit {
    Remove,
    /// Only what is there.
    Replace,
    /// Only what is not there.
    Insert,
    Set,
    /// Before the element of an array that is there.
    InsertElement,
}

/// One value or label, as JSONB.
pub(super) fn node(kind: Kind, text: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len().saturating_add(5));
    put_header(&mut out, kind, text.len())?;
    out.extend(text);
    Ok(out)
}

/// A new value with what the rest of a path wants around it. `None` if that is an
/// element after others that are not there.
fn around(steps: &[Step<'_>], value: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut made = value.to_vec();
    for step in steps.iter().rev() {
        made = match step {
            Step::Label(key) => {
                let mut own = label(key)?;
                own.extend(made);
                node(Kind::Object, &own)?
            }
            Step::Index { place: 0, .. } => node(Kind::Array, &made)?,
            Step::Index { .. } => return Ok(None),
        };
    }
    Ok(Some(made))
}

fn label(key: &super::Key<'_>) -> Result<Vec<u8>> {
    let kind = if key.escaped {
        Kind::Text5
    } else {
        Kind::TextRaw
    };
    if !is_text(kind, key.text) {
        return Err(Wrong::Path);
    }
    node(kind, key.text)
}

impl Json {
    /// Puts something in the place of a range, and corrects the sizes of the elements
    /// around it, the outermost first.
    fn splice(&self, around: &[Element], cut: Range<usize>, with: &[&[u8]]) -> Result<Self> {
        let mut old = cut.len();
        let mut new = with.iter().map(|part| part.len()).sum::<usize>();
        let mut out = Vec::with_capacity(self.0.len().saturating_add(new));
        let mut headers = Vec::with_capacity(around.len());
        for own in around.iter().rev() {
            let size = own.end.saturating_sub(own.first);
            let size = size.saturating_sub(old).saturating_add(new);
            let mut header = Vec::new();
            put_header(&mut header, own.kind, size)?;
            old = own.end.saturating_sub(own.at);
            new = header.len().saturating_add(size);
            headers.push(header);
        }
        let mut place = 0;
        for (own, header) in around.iter().zip(headers.iter().rev()) {
            out.extend(self.0.get(place..own.at).unwrap_or_default());
            out.extend(header);
            place = own.first;
        }
        out.extend(self.0.get(place..cut.start).unwrap_or_default());
        for part in with {
            out.extend(*part);
        }
        out.extend(self.0.get(cut.end..).unwrap_or_default());
        Ok(Self(out))
    }

    /// Changes what a path leads to. If the path leads nowhere, nothing changes.
    pub(super) fn edit(self, path: &[u8], how: Edit, value: &[u8]) -> Result<Self> {
        let mut rest = path.strip_prefix(b"$").ok_or(Wrong::Path)?;
        let mut steps = Vec::new();
        while !rest.is_empty() {
            let (own, more) = step(rest)?;
            steps.push(own);
            rest = more;
        }
        if steps.len() >= super::DEEPEST {
            return Err(Wrong::Path);
        }
        let to_element = matches!(steps.last(), Some(Step::Index { .. }));
        let mut own = self.there(0)?;
        let mut start = own.at;
        let mut outside = Vec::new();
        let mut steps = &steps[..];
        while let [step, rest @ ..] = steps {
            let found = match step {
                Step::Label(key) if own.kind == Kind::Object => {
                    self.labelled(own, &key.unescaped())?
                }
                Step::Index { place, from_end } if own.kind == Kind::Array => {
                    self.indexed(own, *place, *from_end)?
                }
                _ => return Ok(self),
            };
            outside.push(own);
            if let Some(Found { own: found, step }) = found {
                start = match step {
                    Some(Place::Label(label)) => label.at,
                    _ => found.at,
                };
                own = found;
                steps = rest;
                continue;
            }
            if matches!(how, Edit::Remove | Edit::Replace) {
                return Ok(self);
            }
            let label = match step {
                Step::Label(key) => label(key)?,
                // Only right after the last one.
                Step::Index { place, from_end } => {
                    let count = self.count(own)?;
                    let place = if *from_end {
                        count.checked_sub(*place)
                    } else {
                        Some(*place)
                    };
                    if place != Some(count) {
                        return Ok(self);
                    }
                    Vec::new()
                }
            };
            // As in SQLite, a label counts before what cannot be there after it.
            let made = rest.iter().find_map(|step| match step {
                Step::Label(_) => Some(true),
                Step::Index { place: 0, .. } => None,
                Step::Index { .. } => Some(false),
            });
            let first = matches!(step, Step::Label(_)) || made == Some(true);
            if how == Edit::InsertElement && !to_element && first {
                return Err(Wrong::NotElement);
            }
            return match around(rest, value)? {
                Some(made) => self.splice(&outside, own.end..own.end, &[&label, &made]),
                None => Ok(self),
            };
        }
        match how {
            Edit::Insert => Ok(self),
            Edit::InsertElement if !to_element => Err(Wrong::NotElement),
            Edit::InsertElement => self.splice(&outside, own.at..own.at, &[value]),
            Edit::Remove => self.splice(&outside, start..own.end, &[]),
            Edit::Replace | Edit::Set => self.splice(&outside, own.at..own.end, &[value]),
        }
    }
}

/// A value while objects are merged: a part of either JSON, or made.
#[derive(Clone)]
enum Part {
    Of(Range<usize>),
    By(Range<usize>),
    Made(Vec<u8>),
}

/// An object that is being merged.
struct Merging {
    /// The labels, as they are written and as they are meant, and the values.
    members: Vec<(Part, Vec<u8>, Part)>,
    /// What is left of the other object.
    next: usize,
    end: usize,
    /// Which member of the object around it is.
    member: usize,
}

struct Merger<'j> {
    of: &'j Json,
    by: &'j Json,
}

impl Merger<'_> {
    fn bytes<'p>(&'p self, part: &'p Part) -> &'p [u8] {
        match part {
            Part::Of(range) => self.of.0.get(range.clone()).unwrap_or_default(),
            Part::By(range) => self.by.0.get(range.clone()).unwrap_or_default(),
            Part::Made(bytes) => bytes,
        }
    }

    /// Starts to merge an element of the other JSON, which is an object, into a value.
    fn start(&self, value: Part, by: Element, member: usize) -> Result<Merging> {
        let mut members = Vec::new();
        let made;
        let (json, first) = match &value {
            Part::Of(range) => (self.of, range.start),
            Part::By(range) => (self.by, range.start),
            Part::Made(bytes) => {
                made = Json(bytes.clone());
                (&made, 0)
            }
        };
        let part = |start: usize, end: usize| match &value {
            Part::Of(_) => Part::Of(start..end),
            Part::By(_) => Part::By(start..end),
            Part::Made(bytes) => Part::Made(bytes.get(start..end).unwrap_or_default().to_vec()),
        };
        let own = json.there(first)?;
        // Anything but an object is as if it were an empty one.
        let mut place = own.first;
        while own.kind == Kind::Object && place < own.end {
            let label = json.there(place)?;
            let held = json.there(label.end)?;
            members.push((
                part(label.at, label.end),
                json.key(label),
                part(held.at, held.end),
            ));
            place = held.end;
        }
        Ok(Merging {
            members,
            next: by.first,
            end: by.end,
            member,
        })
    }

    fn done(&self, own: &Merging) -> Result<Vec<u8>> {
        let mut inside = Vec::new();
        for (label, _, value) in &own.members {
            inside.extend(self.bytes(label));
            inside.extend(self.bytes(value));
        }
        node(Kind::Object, &inside)
    }
}

impl Json {
    /// A label, as it is meant.
    fn key(&self, label: Element) -> Vec<u8> {
        match label.kind {
            Kind::Text | Kind::TextRaw => self.text(label).to_vec(),
            _ => unescaped(self.text(label)),
        }
    }

    /// Merges another JSON into it, as RFC 7396 says: its objects member by member, and
    /// `null` removes one. `tick` hears of the work, in bytes.
    pub(super) fn patched<E>(
        &self,
        by: &Self,
        wrong: impl Fn(Wrong) -> E,
        mut tick: impl FnMut(usize) -> std::result::Result<(), E>,
    ) -> std::result::Result<Self, E> {
        let root = by.there(0).map_err(&wrong)?;
        if root.kind != Kind::Object {
            return Ok(by.clone());
        }
        let merger = Merger { of: self, by };
        let whole = Part::Of(0..self.0.len());
        let mut open = vec![merger.start(whole, root, 0).map_err(&wrong)?];
        loop {
            let Some(own) = open.last_mut() else {
                return Err(wrong(Wrong::Malformed));
            };
            if own.next >= own.end {
                let made = merger.done(own).map_err(&wrong)?;
                tick(made.len())?;
                let member = own.member;
                open.pop();
                let Some(outside) = open.last_mut() else {
                    return Ok(Self(made));
                };
                if let Some((_, _, value)) = outside.members.get_mut(member) {
                    *value = Part::Made(made);
                }
                continue;
            }
            let label = by.there(own.next).map_err(&wrong)?;
            let value = by.there(label.end).map_err(&wrong)?;
            own.next = value.end;
            let key = by.key(label);
            tick(own.members.len().saturating_add(key.len()))?;
            let place = own.members.iter().position(|(_, own, _)| *own == key);
            if value.kind == Kind::Null {
                if let Some(place) = place {
                    own.members.remove(place);
                }
                continue;
            }
            let member = place.unwrap_or(own.members.len());
            if place.is_none() {
                let label = Part::By(label.at..label.end);
                own.members.push((label, key, Part::Made(vec![0])));
            }
            let Some((_, _, held)) = own.members.get_mut(member) else {
                return Err(wrong(Wrong::Malformed));
            };
            if value.kind == Kind::Object {
                let held = std::mem::replace(held, Part::Made(Vec::new()));
                open.push(merger.start(held, value, member).map_err(&wrong)?);
            } else {
                *held = Part::By(value.at..value.end);
            }
        }
    }
}
