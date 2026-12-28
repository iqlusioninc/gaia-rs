//! Changes the state in a directory and commits it as the next height: each line of the
//! file has a store, a key, and `=` and the value or `-`, in hexadecimal. The new app hash
//! must be the last argument. `forkhub.go` of `gaia-rs` makes such a file.
#![allow(clippy::unwrap_used, reason = "only for tests")]

use anyhow::{Context as _, Result, ensure};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [state, changes, app_hash] = args.as_slice() else {
        anyhow::bail!("usage: change <state> <changes> <app hash>");
    };
    let changes = std::fs::read_to_string(changes)?;
    let mut names: Vec<&str> = changes
        .lines()
        .filter_map(|l| l.split(' ').next())
        .collect();
    names.dedup();
    let all: Vec<String> = std::env::var("STORES")?
        .split(' ')
        .map(Into::into)
        .collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    let mut store = gaia_state::open(state.as_ref(), &all)?;
    for line in changes.lines() {
        let mut words = line.split(' ');
        let mut word = || words.next().context("a short line");
        let (name, key, value) = (word()?, hex::decode(word()?)?, word()?);
        let store = store.get_store_mut(name)?;
        match value.strip_prefix('=') {
            Some(value) => drop(store.set(key, hex::decode(value)?)?),
            None => drop(store.delete(&key)?),
        }
    }
    let id = store.commit()?;
    let got = hex::encode_upper(id.hash);
    println!("state {} app hash {got}, stores {names:?}", id.version);
    ensure!(got == *app_hash, "not {app_hash}");
    Ok(())
}
