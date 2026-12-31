//! Compare the mixed validator example's persisted Rust app hashes with
//! the executions observed on both Go nodes.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use gaia_execution::Stores;

const FIRST: i64 = 3;
type History = BTreeMap<i64, [u8; 32]>;

fn parse(reader: impl BufRead) -> Result<History, String> {
    let mut seen = History::new();
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        let Some(row) = line.strip_prefix("executed ") else {
            continue;
        };
        let (h, hex) = row
            .split_once(" app_hash=")
            .ok_or("missing execution hash")?;
        let height = h.parse::<i64>().map_err(|e| e.to_string())?;
        let mut hash = [0; 32];
        hex::decode_to_slice(hex, &mut hash).map_err(|e| e.to_string())?;
        if seen.insert(height, hash).is_some_and(|old| old != hash) {
            return Err(format!("conflicting execution at height {height}"));
        }
    }
    Ok(seen)
}

// The header at H + 1 commits the application's result at H. Read the
// final result from the committed state, which has no following header.
fn durable(dir: &Path) -> Result<History, String> {
    if !dir.is_dir() {
        return Err(format!("missing data directory {}", dir.display()));
    }
    let stores = Stores::open(dir)?;
    let state = stores.state()?.ok_or("missing committed state")?;
    if state.initial_height != FIRST || state.last_block_height < FIRST {
        return Err("unexpected committed height range".into());
    }
    let mut saved = History::new();
    for height in FIRST..state.last_block_height {
        let meta = stores
            .meta(height + 1)?
            .ok_or_else(|| format!("missing header after {height}"))?;
        if meta.header.height != height + 1 {
            return Err(format!("unexpected header after {height}"));
        }
        saved.insert(
            height,
            meta.header
                .app_hash
                .try_into()
                .map_err(|_| format!("invalid app hash at {height}"))?,
        );
    }
    saved.insert(
        state.last_block_height,
        state.app_hash.try_into().map_err(|_| "invalid last hash")?,
    );
    Ok(saved)
}

fn check_output(saved: &History, observed: &History) -> Result<(), String> {
    for (height, hash) in observed {
        if saved.get(height) != Some(hash) {
            return Err(format!("stdout disagrees with stored result at {height}"));
        }
    }
    Ok(())
}

fn compare(histories: &[History; 4]) -> Result<usize, String> {
    let mut common = usize::MAX;
    let mut results = History::new();
    for (i, history) in histories.iter().enumerate() {
        // Exercise both a successor header and the final state.
        if history.len() < 2 {
            return Err(format!("node {i} has too few results"));
        }
        for (next, (&height, &hash)) in (FIRST..).zip(history) {
            if height != next {
                return Err(format!("node {i} expected height {next}, got {height}"));
            }
            if results.insert(height, hash).is_some_and(|old| old != hash) {
                return Err(format!("node {i} disagrees at height {height}"));
            }
        }
        common = common.min(history.len());
    }
    Ok(common)
}

pub(super) fn verify(dir: &Path) -> Result<(), String> {
    let mut histories: [History; 4] = Default::default();
    for (index, history) in histories.iter_mut().enumerate() {
        let file = File::open(dir.join(format!("{index}.out"))).map_err(|e| e.to_string())?;
        let observed = parse(BufReader::new(file))?;
        if index < 2 {
            let saved = durable(&dir.join(index.to_string()).join("data"))?;
            check_output(&saved, &observed)?;
            *history = saved;
        } else {
            *history = observed;
        }
    }
    let common = compare(&histories)?;
    println!("{common} consecutive app hashes matched both Rust stores and both Go executions");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(height: i64, byte: u8) -> String {
        format!(
            "executed {height} app_hash={}\n",
            hex::encode_upper([byte; 32])
        )
    }

    #[test]
    fn restart_can_repeat_an_identical_result() {
        let output = format!(
            "{}{}sent user hello\n{}",
            line(3, 7),
            line(3, 7),
            line(4, 8)
        );
        let log = parse(output.as_bytes()).unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(
            compare(&[log.clone(), log.clone(), log.clone(), log]).unwrap(),
            2
        );
    }

    #[test]
    fn requires_every_height_and_all_four_histories() {
        let log = parse(format!("{}{}", line(3, 7), line(4, 8)).as_bytes()).unwrap();
        for bad in [
            "".into(),
            line(4, 8),
            format!("{}{}", line(3, 7), line(5, 9)),
            format!("{}{}", line(3, 7), line(4, 3)),
        ] {
            let history = parse(bad.as_bytes()).unwrap();
            assert!(compare(&[log.clone(), log.clone(), log.clone(), history]).is_err());
        }
        let duplicate = format!("{}{}", line(3, 7), line(3, 1));
        assert!(parse(duplicate.as_bytes()).is_err());
        assert!(parse(b"executed 3 app_hash=FA\n".as_slice()).is_err());
    }

    #[test]
    fn a_kill_can_interrupt_stdout_but_cannot_change_a_durable_hash() {
        let saved = parse(format!("{}{}", line(3, 7), line(4, 8)).as_bytes()).unwrap();
        let partial = parse(line(4, 8).as_bytes()).unwrap();
        assert!(check_output(&saved, &partial).is_ok());
        for bad in [line(3, 2), line(5, 9)] {
            assert!(check_output(&saved, &parse(bad.as_bytes()).unwrap()).is_err());
        }
    }
}
