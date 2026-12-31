use axum::{
    extract::{Query, State},
    response::Html,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod airports;
use airports::AIRPORTS;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    home: String,
    areas: Vec<Area>,
    /// Single destinations that the area searches do not return.
    places: Vec<Place>,
    exclude_countries: Vec<String>,
    /// Airport codes that stay on the page when the layover is long.
    always_show: Vec<String>,
    /// Only trips that start within this many weeks are scanned and shown.
    weeks_ahead: u64,
    /// SerpApi `travel_duration`: 1 = weekend, 2 = one week, 3 = two weeks.
    trip_lengths: Vec<u32>,
    /// SerpApi `stops`: 1 = nonstop, 2 = one stop or fewer, 3 = two or fewer.
    stops: u32,
    /// Longest estimated layover. The searches report only the total time, so the
    /// layover is the total minus the estimated nonstop time and `STOP_MINUTES`.
    max_layover_minutes: f64,
    scan_interval_hours: u64,
    good_ratio: f64,
    great_ratio: f64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Area {
    name: String,
    kgmid: String,
    max_duration: u32,
    /// Overrides `Config::trip_lengths` for this area.
    #[serde(default)]
    trip_lengths: Option<Vec<u32>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Place {
    name: String,
    country: String,
    airport: String,
    lat: f64,
    lon: f64,
}

impl Default for Config {
    fn default() -> Self {
        let area = |name: &str, kgmid: &str, max_duration, trip_lengths| Area {
            name: name.into(),
            kgmid: kgmid.into(),
            max_duration,
            trip_lengths,
        };
        Config {
            home: "PIT".into(),
            // Google returns only the most popular destinations of an area, so the
            // small areas each need a search of their own.
            areas: vec![
                area("North America", "/m/059g4", 720, Some(vec![1, 2])),
                area("Caribbean", "/m/0261m", 720, Some(vec![1, 2])),
                area("Central America", "/m/01tzh", 720, None),
                area("South America", "/m/06n3y", 960, None),
            ],
            places: vec![],
            exclude_countries: vec!["Canada".into()],
            always_show: vec!["AUS".into(), "SAN".into()],
            weeks_ahead: 8,
            trip_lengths: vec![2],
            stops: 2,
            max_layover_minutes: 300.0,
            scan_interval_hours: 72,
            good_ratio: 0.80,
            great_ratio: 0.65,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Sample {
    scanned_at: u64,
    home: String,
    dest_id: String,
    name: String,
    country: String,
    lat: f64,
    lon: f64,
    airport: String,
    start_date: String,
    end_date: String,
    price: f64,
    duration_min: f64,
    stops: u32,
    airline: String,
    trip: String,
    /// The search asked for a price that includes a carry-on bag.
    #[serde(default)]
    bags: bool,
    /// Estimated carry-on fee that `with_carry_on` added to `price`. Never stored.
    #[serde(default, skip_serializing_if = "is_zero")]
    fee: f64,
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

#[derive(Deserialize)]
struct ApiResponse {
    error: Option<String>,
    #[serde(default)]
    destinations: Vec<ApiDest>,
}

#[derive(Deserialize)]
struct ApiDest {
    destination_id: Option<String>,
    name: Option<String>,
    country: Option<String>,
    gps_coordinates: Option<Gps>,
    destination_airport: Option<ApiAirport>,
    start_date: Option<String>,
    end_date: Option<String>,
    flight_price: Option<f64>,
    flight_duration: Option<f64>,
    number_of_stops: Option<u32>,
    airline: Option<String>,
}

#[derive(Deserialize)]
struct Gps {
    latitude: f64,
    longitude: f64,
}

#[derive(Deserialize)]
struct ApiAirport {
    code: Option<String>,
}

fn parse_destinations(body: &str, home: &str, trip: &str, now: u64) -> Result<Vec<Sample>, String> {
    let r: ApiResponse = serde_json::from_str(body).map_err(|e| format!("bad JSON: {e}"))?;
    if let Some(e) = r.error {
        return Err(e);
    }
    Ok(r.destinations
        .into_iter()
        .filter_map(|d| {
            let gps = d.gps_coordinates?;
            Some(Sample {
                scanned_at: now,
                home: home.into(),
                dest_id: d.destination_id?,
                name: d.name?,
                country: d.country.unwrap_or_default(),
                lat: gps.latitude,
                lon: gps.longitude,
                airport: d.destination_airport.and_then(|a| a.code).unwrap_or_default(),
                start_date: d.start_date.unwrap_or_default(),
                end_date: d.end_date.unwrap_or_default(),
                price: d.flight_price?,
                duration_min: d.flight_duration?,
                stops: d.number_of_stops.unwrap_or(0),
                airline: d.airline.unwrap_or_default(),
                trip: trip.into(),
                bags: false,
                fee: 0.0,
            })
        })
        .collect())
}

#[derive(Deserialize)]
struct PlaceResponse {
    error: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    #[serde(default)]
    flights: Vec<PlaceFlight>,
}

#[derive(Deserialize)]
struct PlaceFlight {
    price: Option<f64>,
    duration: Option<f64>,
    number_of_stops: Option<u32>,
    airline: Option<String>,
}

/// The cheapest flight to one place that has no more than `max_stops` stops.
fn parse_place(body: &str, place: &Place, max_stops: u32, home: &str, trip: &str, now: u64) -> Result<Option<Sample>, String> {
    let r: PlaceResponse = serde_json::from_str(body).map_err(|e| format!("bad JSON: {e}"))?;
    if let Some(e) = r.error {
        return Err(e);
    }
    let (Some(start_date), Some(end_date)) = (r.start_date, r.end_date) else { return Ok(None) };
    Ok(r.flights
        .into_iter()
        .filter(|f| f.number_of_stops.unwrap_or(0) <= max_stops)
        .filter_map(|f| Some((f.price?, f.duration?, f)))
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(price, duration_min, f)| Sample {
            scanned_at: now,
            home: home.into(),
            dest_id: format!("airport:{}", place.airport),
            name: place.name.clone(),
            country: place.country.clone(),
            lat: place.lat,
            lon: place.lon,
            airport: place.airport.clone(),
            start_date,
            end_date,
            price,
            duration_min,
            stops: f.number_of_stops.unwrap_or(0),
            airline: f.airline.unwrap_or_default(),
            trip: trip.into(),
            bags: false,
            fee: 0.0,
        }))
}

fn no_results(error: &str) -> bool {
    error.contains("hasn't returned any results") || error.contains("Empty results")
}

#[derive(Default)]
struct Shared {
    config: Config,
    samples: Vec<Sample>,
    scanning: bool,
    scan_requested: bool,
    last_error: Option<String>,
}

type App = Arc<Mutex<Shared>>;

const CONFIG_PATH: &str = "data/config.json";
const SAMPLES_PATH: &str = "data/samples.jsonl";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn api_key() -> Option<String> {
    std::env::var("SERPAPI_KEY")
        .ok()
        .or_else(|| fs::read_to_string("data/serpapi_key").ok())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

/// Calendar date (year, month, day) of a Unix time, UTC.
fn date_of(unix: u64) -> (i64, u32, u32) {
    let z = (unix / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m as u32, (doy - (153 * mp + 2) / 5 + 1) as u32)
}

fn iso_date(unix: u64) -> String {
    let (y, m, d) = date_of(unix);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The calendar months that the window from `now` to `weeks` later touches.
fn months_in_window(now: u64, weeks: u64) -> Vec<u32> {
    let (y0, m0, _) = date_of(now);
    let (y1, m1, _) = date_of(now + weeks * 7 * 86400);
    let n = (y1 - y0) * 12 + m1 as i64 - m0 as i64;
    (0..=n.min(5)).map(|i| (m0 - 1 + i as u32) % 12 + 1).collect()
}

fn miles(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let a = ((p2 - p1) / 2.0).sin().powi(2)
        + p1.cos() * p2.cos() * ((lon2 - lon1).to_radians() / 2.0).sin().powi(2);
    3958.8 * 2.0 * a.sqrt().asin()
}

fn home_coords(code: &str) -> Option<(f64, f64)> {
    AIRPORTS.iter().find(|a| a.0 == code).map(|a| (a.2, a.3))
}

fn trip_name(len: u32) -> &'static str {
    match len {
        1 => "weekend",
        2 => "1 week",
        _ => "2 weeks",
    }
}

async fn scan(app: &App, key: &str) -> Result<usize, String> {
    let cfg = app.lock().unwrap().config.clone();
    let client = reqwest::Client::new();
    let t = now();
    let months = months_in_window(t, cfg.weeks_ahead);
    let mut found = Vec::new();
    let search = |params: Vec<(&'static str, String)>| {
        let request = client
            .get("https://serpapi.com/search")
            .query(&[("engine", "google_travel_explore"), ("departure_id", &cfg.home), ("type", "1")])
            .query(&[("currency", "USD"), ("hl", "en"), ("gl", "us"), ("api_key", key)])
            .query(&params)
            .timeout(Duration::from_secs(90));
        async move {
            let r = request.send().await.map_err(|e| e.without_url().to_string())?;
            r.text().await.map_err(|e| e.without_url().to_string())
        }
    };
    for area in &cfg.areas {
        for &month in &months {
            for &len in area.trip_lengths.as_ref().unwrap_or(&cfg.trip_lengths) {
                // Trips of a week or more are priced with a carry-on bag. A weekend
                // search also returns trips under 4 nights, which do not need one.
                let bags = len >= 2;
                let mut params = vec![
                    ("arrival_area_id", area.kgmid.clone()),
                    ("month", month.to_string()),
                    ("travel_duration", len.to_string()),
                    ("stops", cfg.stops.to_string()),
                    ("max_duration", area.max_duration.to_string()),
                ];
                if bags {
                    params.push(("bags", "1".into()));
                }
                let body = search(params).await?;
                let trip = trip_name(len);
                match parse_destinations(&body, &cfg.home, trip, t) {
                    Ok(s) => found.extend(s.into_iter().map(|s| Sample { bags, ..s })),
                    // SerpApi reports an empty result set as an error string.
                    Err(e) if no_results(&e) => {}
                    Err(e) => return Err(format!("{} month {month} {trip}: {e}", area.name)),
                }
            }
        }
    }
    for place in &cfg.places {
        for &month in &months {
            for &len in &cfg.trip_lengths {
                // With the stops and time filters, SerpApi returns no result for a
                // single destination, so the stops limit is applied here.
                let body = search(vec![
                    ("arrival_id", place.airport.clone()),
                    ("month", month.to_string()),
                    ("travel_duration", len.to_string()),
                ])
                .await?;
                let trip = trip_name(len);
                match parse_place(&body, place, cfg.stops.saturating_sub(1), &cfg.home, trip, t) {
                    Ok(s) => found.extend(s),
                    Err(e) if no_results(&e) => {}
                    Err(e) => return Err(format!("{} month {month} {trip}: {e}", place.name)),
                }
            }
        }
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(SAMPLES_PATH)
        .map_err(|e| e.to_string())?;
    for s in &found {
        writeln!(f, "{}", serde_json::to_string(s).unwrap()).map_err(|e| e.to_string())?;
    }
    let n = found.len();
    app.lock().unwrap().samples.extend(found);
    Ok(n)
}

async fn scan_loop(app: App) {
    let mut retry_after = 0;
    loop {
        let due = {
            let s = app.lock().unwrap();
            let last = s
                .samples
                .iter()
                .filter(|x| x.home == s.config.home)
                .map(|x| x.scanned_at)
                .max()
                .unwrap_or(0);
            s.scan_requested
                || (now() > retry_after && now() - last > s.config.scan_interval_hours * 3600)
        };
        if due {
            if let Some(key) = api_key() {
                {
                    let mut s = app.lock().unwrap();
                    s.scanning = true;
                    s.scan_requested = false;
                }
                let r = scan(&app, &key).await;
                let mut s = app.lock().unwrap();
                s.scanning = false;
                match &r {
                    Ok(n) => println!("scan from {}: {n} fares", s.config.home),
                    Err(e) => {
                        eprintln!("scan failed: {e}");
                        // Do not spend the search quota on a failure that repeats.
                        retry_after = now() + 3600;
                    }
                }
                s.last_error = r.err();
            } else {
                app.lock().unwrap().scan_requested = false;
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[derive(Serialize)]
struct Deal {
    #[serde(flatten)]
    sample: Sample,
    nights: Option<i64>,
    miles: f64,
    expected: f64,
    ratio: f64,
    basis: &'static str,
    level: &'static str,
    carry_on: &'static str,
    options: Vec<TripOption>,
}

/// One stored trip to a destination, of any length.
#[derive(Serialize)]
struct TripOption {
    nights: i64,
    start_date: String,
    end_date: String,
    price: f64,
    airline: String,
    stops: u32,
    carry_on: &'static str,
    fee: f64,
    scanned_at: u64,
}

/// Whether the cheapest fare of an airline usually includes a carry-on bag. An
/// estimate from the airline name: the Explore search does not report bags.
fn carry_on(airline: &str) -> &'static str {
    const NO: &[&str] = &["Allegiant", "Breeze", "Frontier", "Spirit", "United", "Avelo", "Sun Country", "Volaris", "Viva", "Avianca", "Arajet", "Flair"];
    const YES: &[&str] = &["American", "Delta", "JetBlue", "Southwest", "Alaska", "Hawaiian", "Copa", "Aeromexico"];
    if NO.iter().any(|a| airline.contains(a)) {
        "no"
    } else if !airline.is_empty() && airline.split(" and ").all(|part| YES.contains(&part.trim())) {
        "yes"
    } else {
        "unknown"
    }
}

/// Estimated round-trip price to add a carry-on to the cheapest fare of an airline
/// that does not include one. Breeze, Frontier and United are measured from PIT.
fn carry_on_fee(airline: &str) -> f64 {
    const FEES: &[(&str, f64)] = &[("United", 130.0), ("Spirit", 90.0), ("Breeze", 80.0), ("Frontier", 75.0)];
    FEES.iter().filter(|f| airline.contains(f.0)).map(|f| f.1).fold(0.0, f64::max).max(if carry_on(airline) == "no" { 70.0 } else { 0.0 })
}

/// A trip of 4 nights or more is shown at a price that includes a carry-on bag.
/// When the search did not ask for one, an estimated fee is added.
fn with_carry_on(s: &Sample) -> Sample {
    let mut s = s.clone();
    if !s.bags && nights(&s).is_some_and(|n| n >= 4) {
        s.fee = carry_on_fee(&s.airline);
        s.price += s.fee;
    }
    s
}

/// "yes": in the price. "added": estimated fee added. Else the airline estimate.
fn bag_label(s: &Sample) -> &'static str {
    if s.bags {
        "yes"
    } else if s.fee > 0.0 {
        "added"
    } else {
        carry_on(&s.airline)
    }
}

/// Extra flight time that one stop adds to a route: the detour, a descent and a climb.
const STOP_MINUTES: f64 = 50.0;

const OPTIONS_PER_LENGTH: usize = 3;
/// Trips from scans older than this are not offered as options.
const OPTION_MAX_AGE: u64 = 9 * 86400;

/// Days from 1970-01-01 of an ISO date.
fn day_number(date: &str) -> Option<i64> {
    let mut p = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (p.next()??, p.next()??, p.next()??);
    let y = if m <= 2 { y - 1 } else { y };
    let (era, mp) = (y.div_euclid(400), (m + 9) % 12);
    let yoe = y - era * 400;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + d - 1;
    Some(era * 146097 + doe - 719468)
}

fn nights(s: &Sample) -> Option<i64> {
    Some(day_number(&s.end_date)? - day_number(&s.start_date)?)
}

/// Page views by trip length. Google's flexible searches return 1 to 4 nights for a
/// weekend and 6 to 9 nights for one week.
const VIEWS: &[(&str, &str)] =
    &[("week", "About 1 week (6 to 9 nights)"), ("short", "Under 4 nights"), ("mid", "4 to 7 nights")];

fn in_view(view: &str, s: &Sample) -> bool {
    match view {
        "week" => s.trip == "1 week",
        "short" => nights(s).is_some_and(|n| n < 4),
        _ => nights(s).is_some_and(|n| (4..=7).contains(&n)),
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

fn deals(samples: &[Sample], cfg: &Config, now: u64, view: &str) -> Vec<Deal> {
    let (first, last) = (iso_date(now), iso_date(now + cfg.weeks_ahead * 7 * 86400));
    let Some((hlat, hlon)) = home_coords(&cfg.home) else { return vec![] };
    let samples: Vec<Sample> = samples.iter().map(with_carry_on).collect();
    let allowed = |s: &&Sample| {
        s.home == cfg.home
            && !cfg.exclude_countries.contains(&s.country)
            && (s.stops == 0
                || cfg.always_show.contains(&s.airport)
                || s.duration_min - (40.0 + miles(hlat, hlon, s.lat, s.lon) / 8.0) - STOP_MINUTES * s.stops as f64
                    <= cfg.max_layover_minutes)
    };
    let usable: Vec<&Sample> = samples.iter().filter(allowed).filter(|s| in_view(view, s)).collect();
    // Every recent trip to a destination, of any length, newest scan first.
    let mut trips: HashMap<&str, Vec<(i64, &Sample)>> = HashMap::new();
    for s in samples.iter().filter(allowed) {
        if now.saturating_sub(s.scanned_at) <= OPTION_MAX_AGE && s.start_date >= first && s.start_date <= last {
            if let Some(n) = nights(s) {
                trips.entry(&s.dest_id).or_default().push((n, s));
            }
        }
    }
    let options = |dest: &str| -> Vec<TripOption> {
        let mut t = trips.get(dest).cloned().unwrap_or_default();
        t.sort_by(|a, b| b.1.scanned_at.cmp(&a.1.scanned_at));
        let mut seen = std::collections::HashSet::new();
        t.retain(|(_, s)| seen.insert((&s.start_date, &s.end_date)));
        t.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.price.total_cmp(&b.1.price)));
        let mut per_length: HashMap<i64, usize> = HashMap::new();
        t.into_iter()
            .filter(|(n, _)| {
                let c = per_length.entry(*n).or_default();
                *c += 1;
                *c <= OPTIONS_PER_LENGTH
            })
            .map(|(n, s)| TripOption {
                nights: n,
                start_date: s.start_date.clone(),
                end_date: s.end_date.clone(),
                price: s.price,
                airline: s.airline.clone(),
                stops: s.stops,
                carry_on: bag_label(s),
                fee: s.fee,
                scanned_at: s.scanned_at,
            })
            .collect()
    };
    let latest = samples.iter().filter(|s| s.home == cfg.home).map(|s| s.scanned_at).max().unwrap_or(0);
    let mut best: HashMap<&str, &Sample> = HashMap::new();
    let mut history: HashMap<&str, Vec<f64>> = HashMap::new();
    for s in &usable {
        history.entry(&s.dest_id).or_default().push(s.price);
        // Older fares stay in the history, but only trips inside the window show.
        if s.scanned_at == latest && s.start_date >= first && s.start_date <= last {
            let e = best.entry(&s.dest_id).or_insert(s);
            if s.price < e.price {
                *e = s;
            }
        }
    }
    // Least-squares line of price against distance, across this scan's destinations.
    let pts: Vec<(f64, f64)> =
        best.values().map(|s| (miles(hlat, hlon, s.lat, s.lon), s.price)).collect();
    let n = pts.len() as f64;
    let (mx, my) = (pts.iter().map(|p| p.0).sum::<f64>() / n, pts.iter().map(|p| p.1).sum::<f64>() / n);
    let sxx: f64 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let slope = if sxx > 0.0 { pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum::<f64>() / sxx } else { 0.0 };

    let mut out: Vec<Deal> = best
        .into_values()
        .map(|s| {
            let d = miles(hlat, hlon, s.lat, s.lon);
            let h = history.get_mut(s.dest_id.as_str()).unwrap();
            // A destination's own history is the better baseline when it has enough fares.
            let (expected, basis) = if h.len() >= 8 {
                (median(h), "typical fare for this destination")
            } else {
                ((my + slope * (d - mx)).max(60.0), "fare for this distance")
            };
            let ratio = s.price / expected;
            let level = if ratio <= cfg.great_ratio {
                "great"
            } else if ratio <= cfg.good_ratio {
                "good"
            } else {
                "normal"
            };
            Deal { sample: s.clone(), nights: nights(s), miles: d, expected, ratio, basis, level, carry_on: bag_label(s), options: options(&s.dest_id) }
        })
        .collect();
    out.sort_by(|a, b| a.ratio.total_cmp(&b.ratio));
    out
}

fn deals_json(s: &Shared, scan_url: Option<String>) -> serde_json::Value {
    let t = now();
    let views: Vec<_> = VIEWS
        .iter()
        .map(|(id, label)| serde_json::json!({ "id": id, "label": label, "deals": deals(&s.samples, &s.config, t, id) }))
        .collect();
    let months = months_in_window(t, s.config.weeks_ahead).len();
    serde_json::json!({
        "home": s.config.home,
        "home_coords": home_coords(&s.config.home),
        "scanned_at": s.samples.iter().filter(|x| x.home == s.config.home).map(|x| x.scanned_at).max(),
        "scanning": s.scanning,
        "has_key": api_key().is_some(),
        "error": s.last_error,
        "airports": AIRPORTS.iter().map(|a| (a.0, a.1)).collect::<Vec<_>>(),
        "searches_per_scan": (s.config.areas.iter().map(|a| a.trip_lengths.as_ref().unwrap_or(&s.config.trip_lengths).len()).sum::<usize>()
            + s.config.places.len() * s.config.trip_lengths.len()) * months,
        // Set on the static site, where a scan starts from this GitHub page.
        "scan_url": scan_url,
        "weeks_ahead": s.config.weeks_ahead,
        "views": views,
    })
}

async fn api_deals(State(app): State<App>) -> Json<serde_json::Value> {
    Json(deals_json(&app.lock().unwrap(), None))
}

async fn api_scan(State(app): State<App>) {
    app.lock().unwrap().scan_requested = true;
}

async fn api_home(State(app): State<App>, Query(q): Query<HashMap<String, String>>) {
    let Some(code) = q.get("code").filter(|c| home_coords(c).is_some()) else { return };
    let mut s = app.lock().unwrap();
    s.config.home = code.clone();
    let _ = fs::write(CONFIG_PATH, serde_json::to_string_pretty(&s.config).unwrap());
}

#[tokio::main]
async fn main() {
    fs::create_dir_all("data").unwrap();
    let config: Config = fs::read_to_string(CONFIG_PATH)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    fs::write(CONFIG_PATH, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let samples = fs::read_to_string(SAMPLES_PATH)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let app: App = Arc::new(Mutex::new(Shared { config, samples, ..Default::default() }));
    let command = std::env::args().nth(1);
    if let Some(command) = command.filter(|c| c == "scan" || c == "site") {
        // Write the static site, after one scan for `scan` and from the stored
        // fares for `site`. A failed scan keeps the last data on the site and
        // exits with an error.
        let r = match api_key() {
            _ if command == "site" => Ok(0),
            Some(key) => scan(&app, &key).await,
            None => Err("no SerpApi key".into()),
        };
        let mut s = app.lock().unwrap();
        s.last_error = r.as_ref().err().cloned();
        let scan_url = std::env::var("GITHUB_REPOSITORY")
            .ok()
            .map(|repo| format!("https://github.com/{repo}/actions/workflows/scan.yml"));
        fs::create_dir_all("site").unwrap();
        fs::write("site/index.html", include_str!("../static/index.html")).unwrap();
        fs::write("site/deals.json", deals_json(&s, scan_url).to_string()).unwrap();
        match r {
            Ok(n) => println!("{command} from {}: {n} new fares", s.config.home),
            Err(e) => {
                eprintln!("scan failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    tokio::spawn(scan_loop(app.clone()));
    let router = Router::new()
        .route("/", get(|| async { Html(include_str!("../static/index.html")) }))
        .route("/deals.json", get(api_deals))
        .route("/scan", post(api_scan))
        .route("/home", post(api_home))
        .with_state(app);
    let addr = std::env::var("FLIGHT_DEALS_ADDR").unwrap_or_else(|_| "0.0.0.0:8737".into());
    println!("flight-deals on http://{addr}");
    axum::serve(tokio::net::TcpListener::bind(&addr).await.unwrap(), router).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, lat: f64, lon: f64, price: f64, dur: f64, stops: u32) -> Sample {
        Sample {
            scanned_at: 1, home: "PIT".into(), dest_id: id.into(), name: id.into(),
            country: "United States".into(), lat, lon, airport: String::new(),
            start_date: "1970-01-20".into(), end_date: String::new(), price,
            duration_min: dur, stops, airline: String::new(), trip: "1 week".into(),
            bags: false, fee: 0.0,
        }
    }

    #[test]
    fn parses_documented_shape() {
        let body = r#"{"destinations":[{"destination_id":"/m/0rh6k","name":"Orlando","country":"United States",
            "gps_coordinates":{"latitude":28.54,"longitude":-81.38},"destination_airport":{"code":"MCO"},
            "start_date":"2027-01-21","end_date":"2027-01-28","flight_price":98,"flight_duration":140,
            "number_of_stops":0,"airline":"Spirit","airline_code":"NK"},{"name":"Hotel only"}]}"#;
        let s = parse_destinations(body, "PIT", "1 week", 1).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].airport.as_str(), s[0].price), ("MCO", 98.0));
        assert!(parse_destinations(r#"{"error":"Invalid API key."}"#, "PIT", "", 1).is_err());
    }

    #[test]
    fn marks_cheap_fare_and_drops_long_layover() {
        let mut v = vec![
            sample("orlando", 28.5, -81.4, 250.0, 140.0, 0),
            sample("denver", 39.7, -105.0, 350.0, 220.0, 0),
            sample("miami", 25.8, -80.2, 280.0, 165.0, 0),
            sample("seattle", 47.6, -122.3, 500.0, 320.0, 0),
            sample("vegas", 36.1, -115.2, 120.0, 270.0, 0),
            sample("phoenix", 33.4, -112.0, 90.0, 900.0, 1),
        ];
        v[5].scanned_at = 1;
        v.push(sample("late", 30.0, -90.0, 10.0, 150.0, 0));
        v[6].start_date = "1970-03-15".into();
        let d = deals(&v, &Config::default(), 0, "week");
        assert_eq!(d[0].sample.dest_id, "vegas");
        assert_eq!(d[0].level, "great");
        assert!(d.iter().all(|x| x.sample.dest_id != "phoenix" && x.sample.dest_id != "late"));
        let mut short = sample("short", 30.0, -90.0, 10.0, 150.0, 0);
        short.end_date = "1970-01-23".into();
        assert!(in_view("short", &short) && !in_view("mid", &short));
        let body = r#"{"start_date":"2027-01-07","end_date":"2027-01-13","flights":[
            {"price":500,"duration":900,"number_of_stops":2,"airline":"X"},
            {"price":730,"duration":423,"number_of_stops":1,"airline":"American"}]}"#;
        let place = &Place { name: "Mérida".into(), country: "Mexico".into(), airport: "MID".into(), lat: 20.937, lon: -89.658 };
        let s = parse_place(body, place, 1, "PIT", "1 week", 1).unwrap().unwrap();
        assert_eq!((s.price, s.dest_id.as_str(), nights(&s)), (730.0, "airport:MID", Some(6)));
        let mut u = sample("u", 30.0, -90.0, 200.0, 150.0, 0);
        (u.airline, u.end_date) = ("United".into(), "1970-01-24".into());
        let w = with_carry_on(&u);
        assert_eq!((w.price, bag_label(&w)), (330.0, "added"));
        u.bags = true;
        assert_eq!((with_carry_on(&u).price, bag_label(&with_carry_on(&u))), (200.0, "yes"));
        (u.bags, u.end_date) = (false, "1970-01-23".into());
        assert_eq!((with_carry_on(&u).price, bag_label(&with_carry_on(&u))), (200.0, "no"));
        assert_eq!((carry_on("Allegiant and Breeze"), carry_on("American and JetBlue"), carry_on("LATAM")), ("no", "yes", "unknown"));
        let mut o: Vec<Sample> = (0..5).map(|i| {
            let mut s = sample("orlando", 28.5, -81.4, 100.0 + i as f64, 140.0, 0);
            s.start_date = format!("1970-01-{:02}", 10 + i);
            s.end_date = format!("1970-01-{:02}", 13 + i);
            s
        }).collect();
        o.push(o[0].clone());
        let d = deals(&o, &Config::default(), 0, "short");
        assert_eq!(d[0].options.iter().map(|x| x.price).collect::<Vec<_>>(), vec![100.0, 101.0, 102.0]);
        assert_eq!(iso_date(1797206400), "2026-12-14");
        assert_eq!(months_in_window(1797206400, 8), vec![12, 1, 2]);
    }
}
