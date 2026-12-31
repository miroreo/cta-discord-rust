//! Renders an on-time report as a PNG, styled like the arrival display: flat line colors,
//! white Helvetica, one bar and one number per route.

use std::collections::HashMap;

use svg::node::element::{ClipPath, Rectangle, Text};
use svg::Document;

use super::not_run::NotRunSummary;
use super::report::{format_delay, route_display_name, RouteSummary, MIN_OBSERVATIONS_TO_RANK};
use super::schedule::RouteInfo;
use super::Agency;
use crate::arrivaldisplay::render_doc;

const WIDTH: u32 = 1000;
const ROW_HEIGHT: f32 = 64.0;
const ROW_PITCH: f32 = 70.0;
const HEADER_HEIGHT: f32 = 100.0;
const FOOTER_HEIGHT: f32 = 36.0;
const SECTION_LABEL_HEIGHT: f32 = 28.0;

const BACKGROUND: &str = "#1e1e1e";
const TRACK: &str = "#2a2a2a";
const GRAY: &str = "#a0a0a0";
const OUTLINE: &str = "#7a7a7a";
/// The tint for trips that ran but not on time: apart from the solid bar, with the numbers over it
/// still legible.
const FADED_OPACITY: f32 = 0.35;
const WHITE: &str = "#ffffff";
const BLACK: &str = "#000000";
/// Bus and Pace routes have no brand colors.
const NEUTRAL: &str = "#4a4f57";

/// Routes shown in each of the "worst" and "best" sections for agencies with many routes.
const SECTION_SIZE: usize = 5;

/// (background, text) for a route, or `None` when the route has no brand color.
fn route_colors(agency: Agency, route_id: &str) -> Option<(&'static str, &'static str)> {
  match (agency, route_id) {
    // CTA rail text follows the arrival display (and CTA): white on every line but Yellow.
    (Agency::CtaRail, "Red") => Some(("#c60c30", WHITE)),
    (Agency::CtaRail, "Blue") => Some(("#00a1de", WHITE)),
    (Agency::CtaRail, "Brn") => Some(("#62361b", WHITE)),
    (Agency::CtaRail, "G") => Some(("#009b3a", WHITE)),
    (Agency::CtaRail, "Org") => Some(("#f9461c", WHITE)),
    (Agency::CtaRail, "P") => Some(("#522398", WHITE)),
    (Agency::CtaRail, "Pink") => Some(("#e27ea6", WHITE)),
    (Agency::CtaRail, "Y") => Some(("#f9e300", BLACK)),
    (Agency::Metra, "BNSF") => Some(("#3ea72d", WHITE)),
    (Agency::Metra, "HC") => Some(("#550e0c", WHITE)),
    (Agency::Metra, "ME") => Some(("#f26a21", WHITE)),
    (Agency::Metra, "MD-N") => Some(("#cc5500", WHITE)),
    (Agency::Metra, "MD-W") => Some(("#ffc20e", BLACK)),
    (Agency::Metra, "NCS") => Some(("#7a3b86", WHITE)),
    (Agency::Metra, "RI") => Some(("#e31837", WHITE)),
    (Agency::Metra, "SWS") => Some(("#0042a8", WHITE)),
    (Agency::Metra, "UP-N") => Some(("#0b6b3a", WHITE)),
    (Agency::Metra, "UP-NW") => Some(("#ffd23f", BLACK)),
    (Agency::Metra, "UP-W") => Some(("#f4a2b8", BLACK)),
    _ => None,
  }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImageRow {
  pub route_id: String,
  pub label: String,
  pub color: String,
  pub text_color: String,
  pub pct: f64,
  pub avg: String,
  /// Trips that never ran, and their part (0 to 1) of the route's trips.
  pub not_run: i64,
  pub not_run_share: f64,
}

/// Longest label drawn; longer GTFS names would run into the numbers on the right.
const MAX_LABEL_CHARS: usize = 34;

/// `#rrggbb` for a GTFS hex color, or `None` if it isn't exactly six hex digits (the value comes
/// from a feed and ends up in the SVG).
fn gtfs_color(hex: Option<&str>) -> Option<String> {
  let hex = hex?.trim_start_matches('#');
  (hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()))
    .then(|| format!("#{}", hex.to_lowercase()))
}

/// The lowest contrast allowed between text and what is behind it: WCAG AA for large text. All
/// row text is large (32px, or bold 19px). CTA's white on Blue and Pink is just under it and is kept.
const MIN_CONTRAST: f64 = 3.0;

/// WCAG contrast ratio of two `#rrggbb` colors, from 1 to 21.
fn contrast(a: &str, b: &str) -> f64 {
  let luminance = |color: &str| {
    let channel = |i: usize| {
      let c = f64::from(u8::from_str_radix(&color[i..i + 2], 16).unwrap_or(0)) / 255.0;
      if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5)
  };
  let (a, b) = (luminance(a), luminance(b));
  (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `preferred` if it can be read on `background`, otherwise whichever of white and black is
/// easier to read there.
fn readable_on(background: &str, preferred: String) -> String {
  if contrast(&preferred, background) >= MIN_CONTRAST {
    return preferred;
  }
  let better = if contrast(WHITE, background) >= contrast(BLACK, background) { WHITE } else { BLACK };
  better.to_string()
}

/// Dark bars vanish against the dark track, so they get an outline.
fn is_dark(color: &str) -> bool {
  let channel = |i: usize| f64::from(u8::from_str_radix(&color[i..i + 2], 16).unwrap_or(0));
  (0.299 * channel(1) + 0.587 * channel(3) + 0.114 * channel(5)) / 255.0 < 0.18
}

/// "22 Clark" for routes known only by id (buses), otherwise the usual display name.
fn route_label(agency: Agency, route_id: &str, names: &HashMap<String, RouteInfo>) -> String {
  let base = route_display_name(agency, route_id);
  let label = match names.get(route_id) {
    Some(info) if base == route_id && !info.name.is_empty() => format!("{route_id} {}", info.name),
    _ => base,
  };
  if label.chars().count() > MAX_LABEL_CHARS {
    let cut: String = label.chars().take(MAX_LABEL_CHARS - 3).collect();
    format!("{}...", cut.trim_end())
  } else {
    label
  }
}

impl ImageRow {
  fn new(agency: Agency, r: &RouteSummary, names: &HashMap<String, RouteInfo>) -> Self {
    // Rail and Metra have fixed brand colors. Bus routes use the colors CTA's feed gives them
    // (they vary by type of service); anything else is neutral.
    let (color, text_color) = match route_colors(agency, &r.route_id) {
      Some((c, t)) => (c.to_string(), t.to_string()),
      None => {
        let info = names.get(&r.route_id);
        let color =
          gtfs_color(info.and_then(|i| i.color.as_deref())).unwrap_or_else(|| NEUTRAL.to_string());
        let text_color =
          gtfs_color(info.and_then(|i| i.text_color.as_deref())).unwrap_or_else(|| WHITE.to_string());
        let text_color = readable_on(&color, text_color);
        (color, text_color)
      }
    };
    ImageRow {
      route_id: r.route_id.clone(),
      not_run: 0,
      not_run_share: 0.0,
      label: route_label(agency, &r.route_id, names),
      color,
      text_color,
      pct: r.on_time_pct(),
      avg: r.avg_delay_secs.map_or_else(|| "n/a".into(), format_delay),
    }
  }
}

#[derive(Debug, PartialEq)]
pub enum Layout {
  /// Every row, worst first.
  List(Vec<ImageRow>),
  /// The worst and best few of many routes. `best` is ordered best first.
  Split { worst: Vec<ImageRow>, best: Vec<ImageRow> },
}

fn by_pct(a: &ImageRow, b: &ImageRow) -> std::cmp::Ordering {
  a.pct.total_cmp(&b.pct).then_with(|| a.label.cmp(&b.label))
}

/// Rail and Metra have few routes, so all are shown. Bus and Pace show the worst and best
/// few among routes with enough observations to rank (one bad arrival isn't a trend).
pub fn select_rows(
  agency: Agency,
  rows: &[RouteSummary],
  names: &HashMap<String, RouteInfo>,
) -> Layout {
  let mut all: Vec<ImageRow> = rows.iter().map(|r| ImageRow::new(agency, r, names)).collect();
  all.sort_by(by_pct);
  if matches!(agency, Agency::CtaRail | Agency::Metra) {
    return Layout::List(all);
  }
  let mut ranked: Vec<ImageRow> = rows
    .iter()
    .filter(|r| r.total >= MIN_OBSERVATIONS_TO_RANK)
    .map(|r| ImageRow::new(agency, r, names))
    .collect();
  ranked.sort_by(by_pct);
  if ranked.is_empty() {
    all.truncate(SECTION_SIZE * 2);
    return Layout::List(all);
  }
  if ranked.len() <= SECTION_SIZE * 2 {
    return Layout::List(ranked);
  }
  let best = ranked.split_off(ranked.len() - SECTION_SIZE).into_iter().rev().collect();
  ranked.truncate(SECTION_SIZE);
  Layout::Split { worst: ranked, best }
}

fn add_not_run(layout: &mut Layout, counts: &[NotRunSummary]) {
  let rows: Vec<&mut ImageRow> = match layout {
    Layout::List(rows) => rows.iter_mut().collect(),
    Layout::Split { worst, best } => worst.iter_mut().chain(best.iter_mut()).collect(),
  };
  for row in rows {
    if let Some(c) = counts.iter().find(|c| c.route_id == row.route_id) {
      row.not_run = c.not_run;
      row.not_run_share = c.not_run_share();
    }
  }
}

fn overall_pct(rows: &[RouteSummary]) -> f64 {
  let total: i64 = rows.iter().map(|r| r.total).sum();
  let on_time: i64 = rows.iter().map(|r| r.on_time).sum();
  if total == 0 { 0.0 } else { on_time as f64 * 100.0 / total as f64 }
}

fn text(x: f32, y: f32, size: u32, content: &str, fill: &str, bold: bool, end: bool) -> Text {
  let t = Text::new(content)
    .set("x", x)
    .set("y", y)
    .set("font-size", size)
    .set("font-family", "Helvetica")
    .set("fill", fill);
  let t = if bold { t.set("font-weight", "bold") } else { t };
  if end { t.set("text-anchor", "end") } else { t }
}

fn rect(x: f32, y: f32, w: f32, h: f32, fill: &str) -> Rectangle {
  Rectangle::new().set("x", x).set("y", y).set("width", w).set("height", h).set("fill", fill)
}

/// The text colors for one side of the bar's edge.
struct TextLayer<'a> {
  side: &'static str,
  x: f32,
  width: f32,
  background: &'a str,
  /// The route name and percentage.
  main: &'a str,
  /// The average delay.
  detail: &'a str,
}

/// The bar can end partway through any of a row's text, so it is all drawn twice, each copy
/// clipped to one side of that edge: the route's text color on the bar, light colors on the track.
fn text_layers(row: &ImageRow, bar: f32) -> [TextLayer<'_>; 2] {
  let on_bar = row.text_color.as_str();
  [
    TextLayer { side: "bar", x: 0.0, width: bar, background: &row.color, main: on_bar, detail: on_bar },
    TextLayer { side: "track", x: bar, width: WIDTH as f32 - bar, background: TRACK, main: WHITE, detail: WHITE },
  ]
}

fn add_row(doc: Document, y: f32, row: &ImageRow) -> Document {
  let right = WIDTH as f32 - 25.0;
  // The row stands for all of the route's trips: the bar for the on-time share of those that ran,
  // a faded stretch for the rest of those that ran, and empty track for those that never did. With none
  // missing, a 100% bar fills the whole row, running under the numbers.
  let missing = WIDTH as f32 * row.not_run_share.clamp(0.0, 1.0) as f32;
  let bar = (WIDTH as f32 - missing) * row.pct.clamp(0.0, 100.0) as f32 / 100.0;
  let fill = if is_dark(&row.color) {
    rect(1.0, y + 1.0, (bar - 2.0).max(0.0), ROW_HEIGHT - 2.0, &row.color)
      .set("stroke", OUTLINE)
      .set("stroke-width", 2)
  } else {
    rect(0.0, y, bar, ROW_HEIGHT, &row.color)
  };
  let pct = format!("{:.0}%", row.pct);
  let avg = match row.not_run {
    0 => format!("avg {}", row.avg),
    // A handful out of thousands (bus routes over a month) must not read as none.
    _ if row.not_run_share < 0.005 => format!("<1% didn't run · avg {}", row.avg),
    _ => format!("{:.0}% didn't run · avg {}", row.not_run_share * 100.0, row.avg),
  };
  let mut doc = doc.add(rect(0.0, y, WIDTH as f32, ROW_HEIGHT, TRACK)).add(fill);
  let off_schedule = WIDTH as f32 - missing - bar;
  if off_schedule > 0.0 {
    doc = doc.add(rect(bar, y, off_schedule, ROW_HEIGHT, &row.color).set("fill-opacity", FADED_OPACITY));
  }
  for layer in text_layers(row, bar) {
    let id = format!("{}-{y}", layer.side);
    let clip = format!("url(#{id})");
    doc = doc
      .add(ClipPath::new().set("id", id).add(rect(layer.x, y, layer.width, ROW_HEIGHT, WHITE)))
      .add(text(25.0, y + 42.0, 32, &row.label, layer.main, true, false).set("clip-path", clip.clone()))
      .add(text(right, y + 32.0, 32, &pct, layer.main, true, true).set("clip-path", clip.clone()))
      .add(text(right, y + 54.0, 19, &avg, layer.detail, true, true).set("clip-path", clip));
  }
  doc
}

fn section_height(rows: &[ImageRow]) -> f32 {
  rows.len() as f32 * ROW_PITCH
}

pub fn build_document(
  agency: Agency,
  subtitle: &str,
  overall: f64,
  layout: &Layout,
) -> Document {
  let mut height = HEADER_HEIGHT + FOOTER_HEIGHT;
  match layout {
    Layout::List(rows) => height += section_height(rows),
    Layout::Split { worst, best } => {
      height += section_height(worst) + section_height(best) + 2.0 * SECTION_LABEL_HEIGHT + 10.0;
    }
  }
  let w = WIDTH as f32;
  let mut doc = Document::new()
    .set("width", WIDTH)
    .set("height", height)
    .set("viewBox", (0.0, 0.0, w, height))
    .add(rect(0.0, 0.0, w, height, BACKGROUND))
    .add(text(25.0, 47.0, 32, &format!("{} on-time performance", agency.display_name()), WHITE, true, false))
    .add(text(25.0, 77.0, 20, subtitle, GRAY, false, false))
    .add(text(w - 25.0, 52.0, 44, &format!("{overall:.1}%"), WHITE, true, true))
    .add(text(w - 25.0, 77.0, 20, "on time", GRAY, false, true));

  let mut y = HEADER_HEIGHT;
  let footer = match layout {
    Layout::List(rows) => {
      for row in rows {
        doc = add_row(doc, y, row);
        y += ROW_PITCH;
      }
      if matches!(agency, Agency::CtaRail | Agency::Metra) {
        "Worst first · estimated from realtime data vs. the schedule".to_string()
      } else {
        format!(
          "Routes with {MIN_OBSERVATIONS_TO_RANK}+ observations · estimated from realtime data vs. the schedule"
        )
      }
    }
    Layout::Split { worst, best } => {
      for (label, rows, gap) in [("WORST 5", worst, 0.0), ("BEST 5", best, 10.0)] {
        y += gap;
        doc = doc.add(text(25.0, y + 20.0, 20, label, GRAY, true, false));
        y += SECTION_LABEL_HEIGHT;
        for row in rows {
          doc = add_row(doc, y, row);
          y += ROW_PITCH;
        }
      }
      format!(
        "Routes with {MIN_OBSERVATIONS_TO_RANK}+ observations · estimated from realtime data vs. the schedule"
      )
    }
  };
  let rows: Vec<&ImageRow> = match layout {
    Layout::List(rows) => rows.iter().collect(),
    Layout::Split { worst, best } => worst.iter().chain(best).collect(),
  };
  let key = if rows.iter().any(|r| r.not_run > 0) {
    "Faded: ran, not on time · Empty: didn't run"
  } else {
    "Faded: ran, not on time"
  };
  let footer = format!("{key} · {footer}");
  doc.add(text(25.0, y + 22.0, 16, &footer, GRAY, false, false))
}

/// A rendered report: the PNG, plus a plain-text summary for alt text.
pub struct ImageReport {
  pub png: Vec<u8>,
  pub summary: String,
}

fn summary_text(agency: Agency, overall: f64, layout: &Layout) -> String {
  let (worst, best) = match layout {
    Layout::List(rows) => (rows.first(), rows.last()),
    Layout::Split { worst, best } => (worst.first(), best.first()),
  };
  let mut out = format!("{} on-time performance: {overall:.1}% overall.", agency.display_name());
  if let (Some(w), Some(b)) = (worst, best) {
    out.push_str(&format!(" Worst: {} at {:.0}%. Best: {} at {:.0}%.", w.label, w.pct, b.label, b.pct));
  }
  out
}

/// `None` when there is nothing to show or the image couldn't be rendered; callers fall back to text.
pub fn render_report(
  agency: Agency,
  subtitle: &str,
  rows: &[RouteSummary],
  names: &HashMap<String, RouteInfo>,
  not_run: &[NotRunSummary],
) -> Option<ImageReport> {
  if rows.is_empty() {
    return None;
  }
  let overall = overall_pct(rows);
  let mut layout = select_rows(agency, rows, names);
  add_not_run(&mut layout, not_run);
  let subtitle = match agency {
    Agency::CtaBus | Agency::Pace => format!("{subtitle} · {} routes", rows.len()),
    _ => subtitle.to_string(),
  };
  let doc = build_document(agency, &subtitle, overall, &layout);
  match render_doc(&doc) {
    Ok(png) => Some(ImageReport { png, summary: summary_text(agency, overall, &layout) }),
    Err(e) => {
      println!("OTP: couldn't render the {} report image: {e:?}", agency.display_name());
      None
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(route: &str, total: i64, on_time: i64) -> RouteSummary {
    RouteSummary { route_id: route.into(), total, on_time, avg_delay_secs: Some(90.0) }
  }

  fn labels(rows: &[ImageRow]) -> Vec<&str> {
    rows.iter().map(|r| r.label.as_str()).collect()
  }

  #[test]
  fn rail_shows_every_line_worst_first_in_line_colors() {
    let rows = [row("G", 100, 95), row("Org", 100, 56), row("Y", 100, 93)];
    let Layout::List(list) = select_rows(Agency::CtaRail, &rows, &HashMap::new()) else { panic!("expected a list") };
    assert_eq!(labels(&list), ["Orange Line", "Yellow Line", "Green Line"]);
    assert_eq!((list[0].color.as_str(), list[0].text_color.as_str()), ("#f9461c", WHITE));
    assert_eq!((list[1].color.as_str(), list[1].text_color.as_str()), ("#f9e300", BLACK));
  }

  #[test]
  fn heritage_corridor_uses_its_brand_color() {
    let Layout::List(list) = select_rows(Agency::Metra, &[row("HC", 50, 40)], &HashMap::new()) else { panic!() };
    assert_eq!(list[0].label, "Heritage Corridor");
    assert_eq!(list[0].color, "#550e0c");
  }

  #[test]
  fn bus_splits_into_worst_and_best_five_of_well_sampled_routes() {
    // r00 is the worst but has too few observations to rank.
    let rows: Vec<_> = (0..20)
      .map(|i| row(&format!("r{i:02}"), if i == 0 { 3 } else { 100 }, i64::from(i) * 5))
      .collect();
    let Layout::Split { worst, best } = select_rows(Agency::CtaBus, &rows, &HashMap::new()) else { panic!("expected a split") };
    assert_eq!(labels(&worst), ["r01", "r02", "r03", "r04", "r05"]);
    assert_eq!(labels(&best), ["r19", "r18", "r17", "r16", "r15"]);
    assert!(worst.iter().all(|r| r.color == NEUTRAL));
  }

  #[test]
  fn a_short_bus_list_is_not_split() {
    let rows: Vec<_> = (0..8).map(|i| row(&format!("r{i}"), 100, 50 + i64::from(i))).collect();
    let Layout::List(list) = select_rows(Agency::CtaBus, &rows, &HashMap::new()) else { panic!("expected a list") };
    assert_eq!(list.len(), 8);
    assert_eq!(list[0].label, "r0");
  }

  #[test]
  fn bus_with_nothing_rankable_still_shows_something() {
    let rows: Vec<_> = (0..4).map(|i| row(&format!("r{i}"), 2, 1)).collect();
    let Layout::List(list) = select_rows(Agency::CtaBus, &rows, &HashMap::new()) else { panic!("expected a list") };
    assert_eq!(list.len(), 4);
  }

  #[test]
  fn bus_routes_are_labeled_with_their_gtfs_names() {
    let names = infos(&[("22", "Clark", None, None), ("X49", "Western Express", None, None)]);
    let Layout::List(list) = select_rows(Agency::CtaBus, &[row("22", 100, 90), row("7", 100, 80)], &names) else {
      panic!("expected a list")
    };
    // Routes without a known name fall back to the id.
    assert_eq!(labels(&list), ["7", "22 Clark"]);
    assert_eq!(route_label(Agency::CtaBus, "X49", &names), "X49 Western Express");
  }

  fn infos(list: &[(&str, &str, Option<&str>, Option<&str>)]) -> HashMap<String, RouteInfo> {
    list
      .iter()
      .map(|(id, name, color, text)| {
        (
          id.to_string(),
          RouteInfo {
            name: name.to_string(),
            color: color.map(str::to_string),
            text_color: text.map(str::to_string),
          },
        )
      })
      .collect()
  }

  #[test]
  fn bus_routes_use_the_color_for_their_type_of_service() {
    let names = infos(&[
      ("X49", "Western Express", Some("b71234"), Some("ffffff")),
      ("9", "Ashland", Some("212121"), Some("ffffff")),
      ("J14", "Jeffery Jump", Some("0065bd"), Some("FFFFFF")),
      ("22", "Clark", None, None),
      ("7", "Harrison", Some("not-a-color"), Some("<script>")),
    ]);
    let rows = [row("X49", 100, 50), row("9", 100, 60), row("J14", 100, 70), row("22", 100, 80), row("7", 100, 90)];
    let Layout::List(list) = select_rows(Agency::CtaBus, &rows, &names) else { panic!("expected a list") };
    let colors: Vec<(&str, &str)> = list.iter().map(|r| (r.color.as_str(), r.text_color.as_str())).collect();
    assert_eq!(
      colors,
      [
        ("#b71234", "#ffffff"),
        ("#212121", "#ffffff"),
        ("#0065bd", "#ffffff"),
        (NEUTRAL, WHITE), // no color in the feed
        (NEUTRAL, WHITE), // malformed colors are ignored
      ]
    );
  }

  #[test]
  fn only_very_dark_bars_get_an_outline() {
    assert!(is_dark("#212121"));
    assert!(is_dark("#550e0c"));
    assert!(!is_dark("#62361b"));
    assert!(!is_dark("#522398"));
    assert!(!is_dark("#565a5c"));
  }

  #[test]
  fn row_text_is_readable_on_every_line_at_every_bar_length() {
    let mut routes: Vec<(Agency, &str)> = ["Red", "Blue", "Brn", "G", "Org", "P", "Pink", "Y"]
      .map(|r| (Agency::CtaRail, r))
      .into();
    routes.extend(
      ["BNSF", "HC", "ME", "MD-N", "MD-W", "NCS", "RI", "SWS", "UP-N", "UP-NW", "UP-W"]
        .map(|r| (Agency::Metra, r)),
    );
    // Bus colors come from the feed, including pairs nobody could read; Pace has none.
    routes.extend([(Agency::CtaBus, "light"), (Agency::CtaBus, "dark"), (Agency::Pace, "208")]);
    let names = infos(&[
      ("light", "White on yellow", Some("ffff00"), Some("ffffff")),
      ("dark", "Black on navy", Some("000040"), Some("000000")),
    ]);

    for (agency, route_id) in routes {
      if agency == Agency::CtaRail {
        let cta_text = if route_id == "Y" { BLACK } else { WHITE };
        assert_eq!(ImageRow::new(agency, &row(route_id, 1, 1), &names).text_color, cta_text, "{route_id}");
      }
      for on_time in 0..=100 {
        let image_row = ImageRow::new(agency, &row(route_id, 100, on_time), &names);
        let bar = WIDTH as f32 * on_time as f32 / 100.0;
        let layers = text_layers(&image_row, bar);
        // The two layers cover the whole row and meet at the end of the bar.
        assert_eq!((layers[0].x, layers[0].width, layers[1].x), (0.0, bar, bar));
        assert_eq!(layers[1].x + layers[1].width, WIDTH as f32);
        for layer in &layers {
          for color in [layer.main, layer.detail] {
            let ratio = contrast(color, layer.background);
            // CTA's own white-on-Blue and white-on-Pink, allowed just under the usual minimum.
            let cta_white = agency == Agency::CtaRail
              && ["Blue", "Pink"].contains(&route_id)
              && layer.side == "bar"
              && color == WHITE;
            let minimum = if cta_white { 2.7 } else { MIN_CONTRAST };
            assert!(
              ratio >= minimum,
              "{route_id} at {on_time}%: {color} on {} ({}) is only {ratio:.2}:1",
              layer.background,
              layer.side,
            );
          }
        }
      }
    }
  }

  #[test]
  fn rail_names_ignore_gtfs_long_names() {
    let names = infos(&[("Red", "Howard-95th/Dan Ryan", Some("c60c30"), None)]);
    assert_eq!(route_label(Agency::CtaRail, "Red", &names), "Red Line");
  }

  #[test]
  fn very_long_names_are_shortened() {
    let names = infos(&[("146", "Inner DuSable Lake Shore Express/Michigan Avenue", None, None)]);
    let label = route_label(Agency::CtaBus, "146", &names);
    assert_eq!(label.chars().count(), MAX_LABEL_CHARS);
    assert!(label.ends_with("..."), "{label}");
  }

  #[test]
  fn overall_is_weighted_by_observations() {
    assert!((overall_pct(&[row("a", 100, 50), row("b", 300, 300)]) - 87.5).abs() < 1e-9);
  }

  #[test]
  fn summary_names_the_worst_and_best_routes() {
    let rows = [row("Org", 100, 56), row("G", 100, 95)];
    let layout = select_rows(Agency::CtaRail, &rows, &HashMap::new());
    let s = summary_text(Agency::CtaRail, overall_pct(&rows), &layout);
    assert_eq!(
      s,
      "CTA Rail on-time performance: 75.5% overall. Worst: Orange Line at 56%. Best: Green Line at 95%."
    );
  }

  #[test]
  fn renders_a_png() {
    let rows = [row("Red", 100, 82), row("Blue", 100, 77)];
    let report = render_report(Agency::CtaRail, "Saturday, December 26", &rows, &HashMap::new(), &[]).expect("rendered");
    assert_eq!(&report.png[..8], b"\x89PNG\r\n\x1a\n");
  }

  #[test]
  fn no_rows_means_no_image() {
    assert!(render_report(Agency::CtaRail, "x", &[], &HashMap::new(), &[]).is_none());
  }
}
