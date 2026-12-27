use celestia_proto::cosmos::base::v1beta1::DecCoin;
use grpc_query::{QResult, QueryError};
use sdk::Context;
use sdk::dec_coins::{self, DecCoins};

use super::{PARAMS_KEY, Params, STATE_KEY, STORE, State, load, min_gas_price};
use crate::query::{run, types};

types! { "feemarket.feemarket.v1"
    ParamsRequest {}
    ParamsResponse {
        params: Option<Params> = (message, optional, tag = "1"),
    }
    StateRequest {}
    StateResponse {
        state: Option<State> = (message, optional, tag = "1"),
    }
    GasPriceRequest {
        denom: String = (string, tag = "1"),
    }
    GasPriceResponse {
        price: Option<DecCoin> = (message, optional, tag = "1"),
    }
    GasPricesRequest {}
    GasPricesResponse {
        prices: Vec<DecCoin> = (message, repeated, tag = "1"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(match path.strip_prefix("/feemarket.feemarket.v1.Query/")? {
        "Params" => run(ctx, request, |ctx, _: ParamsRequest| {
            let params = Some(load(ctx, STORE, PARAMS_KEY)?);
            Ok(ParamsResponse { params })
        }),
        "State" => run(ctx, request, |ctx, _: StateRequest| {
            let state = Some(load(ctx, STORE, STATE_KEY)?);
            Ok(StateResponse { state })
        }),
        "GasPrice" => run(ctx, request, gas_price),
        "GasPrices" => run(ctx, request, |ctx, _: GasPricesRequest| {
            let mut prices = price(ctx)?;
            prices.0.retain(|price| !price.is_zero());
            let prices = prices.to_proto();
            Ok(GasPricesResponse { prices })
        }),
        _ => return None,
    })
}

/// The price, in the only token that fees can be paid in.
fn price(ctx: &mut Context<'_>) -> QResult<DecCoins> {
    let amount = min_gas_price(ctx)?;
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    let price = dec_coins::DecCoin::new(params.fee_denom, amount);
    Ok(DecCoins(vec![price]))
}

fn gas_price(ctx: &mut Context<'_>, query: GasPriceRequest) -> QResult<GasPriceResponse> {
    let mut price = price(ctx)?.to_proto().into_iter();
    let price = price.find(|price| price.denom == query.denom);
    if price.is_none() {
        // `DefaultFeemarketDenomResolver`
        return Err(QueryError::Plain("error resolving denom".into()));
    }
    Ok(GasPriceResponse { price })
}
