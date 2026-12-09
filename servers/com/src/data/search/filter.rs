use std::collections::HashSet;
use serde::{Serialize, Deserialize};

/// A bar size (`1min`, `4h`, `1day`, `1week`...). Which sizes are kept is set when the data
/// server starts (`--bar-sizes`), and the provider's mapping says which it can serve.
pub use ezt_data::BarSize as Interval;

/// This is to be used to create a search filter can be used for quoting,
/// searching, and time series.
/// 
/// # Example
///
/// ```
/// use com::data::search::Filter;
///
/// let symbols = vec!["AAPL".to_string(), "GOOG".to_string(), "MSFT".to_string()];
/// let filter = Filter::new()
///     .symbols(&symbols)
///     .country("US".to_string())
///     .exchange("NASDAQ".to_string());
/// assert_eq!(filter.symbols.len(), 3);
/// assert_eq!(filter.exchange.as_deref(), Some("NASDAQ"));
/// ```
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Filter {
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub symbols: HashSet<String>,
    pub country: Option<String>,
    pub exchange: Option<String>,
    pub mic: Option<String>,
    pub instrument_type: Option<String>,
    pub interval: Option<Interval>,
}

impl Filter {
    pub fn new() -> Self {
        Self {
            start: None,
            end: None,
            symbols: HashSet::new(),
            country: None,
            exchange: None,
            mic: None,
            instrument_type: None,
            interval: None,
        }
    }

    pub fn start(mut self, date: i64) -> Self {
        self.start = Some(date);
        self
    }

    pub fn end(mut self, date: i64) -> Self {
        self.end = Some(date);
        self
    }

    pub fn symbol(mut self, symbol: String) -> Self {
        self.symbols.insert(symbol);
        self
    }

    pub fn exchange(mut self, exchange: String) -> Self {
        self.exchange = Some(exchange);
        self
    }

    pub fn mic(mut self, mic: String) -> Self {
        self.mic = Some(mic);
        self
    }

    pub fn country(mut self, country: String) -> Self {
        self.country = Some(country);
        self
    }

    pub fn symbols(mut self, symbols: &Vec<String>) -> Self {
        let set: HashSet<String> = self.symbols.union(
                &HashSet::from_iter(symbols.iter().cloned()))
                .map(|x| x.to_owned()).collect();
        self.symbols = set;
        self
    }

    pub fn interval(mut self, int: Interval) -> Self {
        self.interval = Some(int);
        self
    }
}