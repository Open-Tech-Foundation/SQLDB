//! Checks that a [`Storage`] keeps the rules of the trait. Every version runs
//! the same checks, a host's own included.

use otf_sqldb_storage::{Result, Role, Storage};

use crate::Rng;

/// Does `steps` random operations on the storage, which must be empty, and on a
/// plain model, comparing them after each.
///
/// # Errors
///
/// The first difference, or the storage's own error, with the step it was at.
pub fn check(storage: &dyn Storage, seed: u64, steps: u32) -> std::result::Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut model: [Option<Vec<u8>>; 3] = [None, None, None];
    // A host may create the database file on opening it.
    model[0] = storage
        .size(Role::Database)
        .map_err(|error| error.to_string())?
        .map(|_| Vec::new());
    for step in 0..steps {
        let which = rng.index(3);
        let (Some(role), Some(expected)) = (Role::ALL.get(which), model.get_mut(which)) else {
            continue;
        };
        let action = one(storage, *role, expected, &mut rng);
        match action.map(|name| (name, same(storage, *role, expected.as_deref(), &mut rng))) {
            Ok((_, Ok(true))) => {}
            Ok((name, Ok(false))) => {
                return Err(format!("step {step}: {role:?} differs after {name}"));
            }
            Ok((name, Err(error))) => {
                return Err(format!("step {step}: {role:?} after {name}: {error}"));
            }
            Err(error) => return Err(format!("step {step}: {role:?}: {error}")),
        }
    }
    Ok(())
}

fn one(
    storage: &dyn Storage,
    role: Role,
    model: &mut Option<Vec<u8>>,
    rng: &mut Rng,
) -> Result<&'static str> {
    let at = rng.index(10_000);
    let at64 = u64::try_from(at).unwrap_or(0);
    match rng.below(10) {
        0 => {
            storage.remove(role)?;
            *model = None;
            Ok("remove")
        }
        1 => {
            storage.truncate(role, at64)?;
            model.get_or_insert_default().resize(at, 0);
            Ok("truncate")
        }
        2 => {
            storage.sync(role)?;
            Ok("sync")
        }
        _ => {
            let len = rng.index(5_000);
            let byte = u8::try_from(rng.below(256)).unwrap_or(0);
            let bytes = vec![byte; len];
            storage.write(role, at64, &bytes)?;
            let model = model.get_or_insert_default();
            let end = at.saturating_add(len);
            if len > 0 && model.len() < end {
                model.resize(end, 0);
            }
            if let Some(target) = model.get_mut(at..end) {
                target.fill(byte);
            }
            Ok("write")
        }
    }
}

/// Compares the size, the whole content, and one read across the end.
fn same(storage: &dyn Storage, role: Role, model: Option<&[u8]>, rng: &mut Rng) -> Result<bool> {
    let size = model.map(|bytes| u64::try_from(bytes.len()).unwrap_or(0));
    if storage.size(role)? != size {
        return Ok(false);
    }
    let model = model.unwrap_or_default();
    for at in [0, rng.index(12_000)] {
        // Bytes past what was read must stay as they were.
        let mut buffer = vec![0xEE; 16_000];
        let count = storage.read(role, u64::try_from(at).unwrap_or(0), &mut buffer)?;
        let expected = model.get(at..).unwrap_or_default();
        let (read, rest) = buffer.split_at(count.min(buffer.len()));
        if read != expected || rest.iter().any(|byte| *byte != 0xEE) {
            return Ok(false);
        }
    }
    Ok(true)
}
