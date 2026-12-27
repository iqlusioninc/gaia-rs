//! `PrepareProposal`: which transactions of the mempool go into a block.

use sdk::Result;
use txdecode::default_tx_decode;

/// As much as fits, in the order of `txs`: `DefaultProposalHandler` without a
/// mempool of the app's own (`max-txs = -1`). It does not look at whether they
/// would succeed.
///
/// One that cannot be decoded makes Gaia return them all. `CometBFT` then
/// fails if they are too many.
pub(crate) fn select(txs: Vec<Vec<u8>>, max_bytes: u64, max_gas: u64) -> Vec<Vec<u8>> {
    match fitting(&txs, max_bytes, max_gas) {
        Ok(Some(selected)) => selected,
        Ok(None) | Err(_) => txs,
    }
}

/// `None` if Go panics.
fn fitting(txs: &[Vec<u8>], max_bytes: u64, max_gas: u64) -> Result<Option<Vec<Vec<u8>>>> {
    let mut selected = vec![];
    let (mut bytes, mut gas) = (0u64, 0u64);
    for tx in txs {
        let decoded = default_tx_decode(tx)?;
        let Some(fee) = decoded.auth_info.fee else {
            return Ok(None);
        };
        // In a block, each has a tag and its length before it.
        let size = (1 + prost::length_delimiter_len(tx.len()) + tx.len()) as u64;
        // Go's sum of the gas limits overflows, too.
        let new_gas = gas.wrapping_add(fee.gas_limit);
        if bytes + size <= max_bytes && (max_gas == 0 || new_gas <= max_gas) {
            bytes += size;
            gas = new_gas;
            selected.push(tx.clone());
        }
        if bytes >= max_bytes || (max_gas > 0 && gas >= max_gas) {
            break;
        }
    }
    Ok(Some(selected))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use cosmwasm_std::Binary;
    use serde::Deserialize;

    use super::*;

    #[derive(Deserialize)]
    struct Case {
        name: String,
        /// Places in the list of all transactions.
        txs: Vec<usize>,
        max_bytes: i64,
        max_gas: i64,
        selected: Vec<usize>,
    }

    #[derive(Deserialize)]
    struct Fixtures {
        txs: Vec<Binary>,
        cases: Vec<Case>,
    }

    /// With what Gaia v29.2.1 selected. `testdata/selections_test.go` writes
    /// the file.
    #[test]
    fn selects_transactions_as_gaia_does() {
        let fixtures = include_str!("../testdata/selections.json");
        let Fixtures { txs, cases } = serde_json::from_str(fixtures).unwrap();
        let find = |places: &[usize]| -> Vec<Vec<u8>> {
            places.iter().map(|i| txs[*i].to_vec()).collect()
        };
        assert!(cases.len() > 100);
        for case in &cases {
            let limits = (case.max_bytes.cast_unsigned(), case.max_gas.cast_unsigned());
            let selected = select(find(&case.txs), limits.0, limits.1);
            assert!(selected == find(&case.selected), "{}", case.name);
        }
    }
}
