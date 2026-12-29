//! `/subscribe`: a private setup panel where a server chooses, for each feed, which channel it is
//! posted in: CTA alerts, Metra alerts and the daily on-time report of each agency. The panel edits one
//! feed at a time (picked in the first menu and carried in the other components' custom ids), every
//! change is saved straight away, and the panel is always redrawn from the database.

use std::collections::{HashMap, HashSet};

use serenity::all::{
  ButtonStyle, ChannelId, ChannelType, CommandInteraction, ComponentInteraction,
  ComponentInteractionDataKind, Context, CreateActionRow, CreateButton, CreateInteractionResponse,
  CreateInteractionResponseMessage, CreateSelectMenu, CreateSelectMenuKind,
  CreateSelectMenuOption, GuildId, InteractionContext, Member, Permissions, UserId,
};
use serenity::builder::CreateCommand;
use sqlx::{Pool, Postgres, Transaction};

use crate::metrics::Agency;
use crate::CTAShared;

const TARGET_MENU: &str = "subscribe:target";
const CHANNEL_MENU: &str = "subscribe:channel:";
const OFF_BUTTON: &str = "subscribe:off:";
const PARTIAL_BUTTON: &str = "subscribe:partial:";

/// One thing a server can subscribe to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Target {
  /// CTA service alerts.
  Alerts,
  MetraAlerts,
  Report(Agency),
}

impl Target {
  fn all() -> Vec<Target> {
    [Target::Alerts, Target::MetraAlerts]
      .into_iter()
      .chain(Agency::ALL.into_iter().map(Target::Report))
      .collect()
  }

  fn key(self) -> &'static str {
    match self {
      Target::Alerts => "alerts",
      Target::MetraAlerts => "metra_alerts",
      Target::Report(a) => a.as_str(),
    }
  }

  fn parse(key: &str) -> Option<Self> {
    match key {
      "alerts" => Some(Target::Alerts),
      "metra_alerts" => Some(Target::MetraAlerts),
      _ => Agency::parse(key).map(Target::Report),
    }
  }

  fn label(self) -> String {
    match self {
      Target::Alerts => "CTA alerts".to_string(),
      Target::MetraAlerts => "Metra alerts".to_string(),
      Target::Report(a) => format!("{} daily report", a.display_name()),
    }
  }

  fn blurb(self) -> &'static str {
    match self {
      Target::Alerts => "CTA rail service alerts as they are published",
      Target::MetraAlerts => "Metra service alerts as they are published",
      Target::Report(_) => "Yesterday's on-time performance, posted at 3 AM",
    }
  }
}

/// Where each feed is currently posted; a feed that is off has no channel.
#[derive(Debug, Clone, Default, PartialEq)]
struct State {
  alerts: Option<i64>,
  metra_alerts: Option<i64>,
  reports: HashMap<Agency, i64>,
  /// Agencies whose subscription also gets partial reports.
  partials: HashSet<Agency>,
}

impl State {
  fn channel(&self, target: Target) -> Option<i64> {
    match target {
      Target::Alerts => self.alerts,
      Target::MetraAlerts => self.metra_alerts,
      Target::Report(a) => self.reports.get(&a).copied(),
    }
  }
}

async fn load_state(db: &Pool<Postgres>, guild: GuildId) -> Result<State, sqlx::Error> {
  let guild = guild.get() as i64;
  let alerts = sqlx::query_scalar::<_, Option<i64>>(
    "SELECT alert_channel FROM guilds WHERE guild_id = $1 AND COALESCE(has_alerts, false);",
  )
  .bind(guild)
  .fetch_optional(db)
  .await?
  .flatten();
  let metra_alerts = sqlx::query_scalar::<_, i64>(
    "SELECT channel_id FROM metra_alert_channels WHERE guild_id = $1;",
  )
  .bind(guild)
  .fetch_optional(db)
  .await?;
  let rows = sqlx::query_as::<_, (String, i64, bool)>(
    "SELECT agency, channel_id, partial FROM otp_report_channels WHERE guild_id = $1;",
  )
  .bind(guild)
  .fetch_all(db)
  .await?;
  let mut state = State { alerts, metra_alerts, ..State::default() };
  for (agency, channel, partial) in rows {
    let Some(agency) = Agency::parse(&agency) else { continue };
    state.reports.insert(agency, channel);
    if partial {
      state.partials.insert(agency);
    }
  }
  Ok(state)
}

/// Posts `target` to `channel`, registering the server if it's new.
async fn save_channel(
  db: &Pool<Postgres>,
  guild: GuildId,
  name: Option<&str>,
  target: Target,
  channel: ChannelId,
) -> Result<(), sqlx::Error> {
  let mut tx = db.begin().await?;
  let (guild, channel) = (guild.get() as i64, channel.get() as i64);
  match target {
    Target::Alerts => {
      sqlx::query(
        "INSERT INTO guilds(guild_id, guild_name, has_alerts, alert_channel) VALUES ($1, $2, true, $3)
         ON CONFLICT (guild_id) DO UPDATE SET
           has_alerts = true,
           alert_channel = EXCLUDED.alert_channel,
           guild_name = COALESCE(EXCLUDED.guild_name, guilds.guild_name);",
      )
      .bind(guild)
      .bind(name)
      .bind(channel)
      .execute(&mut *tx)
      .await?;
    }
    Target::MetraAlerts => {
      register_guild(&mut tx, guild, name).await?;
      sqlx::query(
        "INSERT INTO metra_alert_channels(guild_id, channel_id) VALUES ($1, $2)
         ON CONFLICT (guild_id) DO UPDATE SET channel_id = EXCLUDED.channel_id;",
      )
      .bind(guild)
      .bind(channel)
      .execute(&mut *tx)
      .await?;
    }
    Target::Report(agency) => {
      register_guild(&mut tx, guild, name).await?;
      sqlx::query(
        "INSERT INTO otp_report_channels(guild_id, agency, channel_id) VALUES ($1, $2, $3)
         ON CONFLICT (guild_id, agency) DO UPDATE SET channel_id = EXCLUDED.channel_id;",
      )
      .bind(guild)
      .bind(agency.as_str())
      .bind(channel)
      .execute(&mut *tx)
      .await?;
    }
  }
  tx.commit().await
}

/// The `guilds` row the other tables hang off, for feeds other than CTA alerts. A server that only
/// wants those isn't subscribed to CTA alerts (`has_alerts` stays off).
async fn register_guild(
  tx: &mut Transaction<'_, Postgres>,
  guild: i64,
  name: Option<&str>,
) -> Result<(), sqlx::Error> {
  sqlx::query(
    "INSERT INTO guilds(guild_id, guild_name, has_alerts) VALUES ($1, $2, false)
     ON CONFLICT (guild_id) DO UPDATE SET
       guild_name = COALESCE(EXCLUDED.guild_name, guilds.guild_name);",
  )
  .bind(guild)
  .bind(name)
  .execute(&mut **tx)
  .await?;
  Ok(())
}

async fn turn_off(db: &Pool<Postgres>, guild: GuildId, target: Target) -> Result<(), sqlx::Error> {
  let guild = guild.get() as i64;
  match target {
    Target::Alerts => {
      sqlx::query("UPDATE guilds SET has_alerts = false WHERE guild_id = $1;")
        .bind(guild)
        .execute(db)
        .await?;
    }
    Target::MetraAlerts => {
      sqlx::query("DELETE FROM metra_alert_channels WHERE guild_id = $1;")
        .bind(guild)
        .execute(db)
        .await?;
    }
    Target::Report(agency) => {
      sqlx::query("DELETE FROM otp_report_channels WHERE guild_id = $1 AND agency = $2;")
        .bind(guild)
        .bind(agency.as_str())
        .execute(db)
        .await?;
    }
  }
  Ok(())
}

/// Ticks or unticks partial reports for an agency. `false` if the server isn't subscribed to it,
/// which happens when an old panel is used after the report was turned off.
async fn toggle_partial(db: &Pool<Postgres>, guild: GuildId, agency: Agency) -> Result<bool, sqlx::Error> {
  let result = sqlx::query("UPDATE otp_report_channels SET partial = NOT partial WHERE guild_id = $1 AND agency = $2;")
    .bind(guild.get() as i64)
    .bind(agency.as_str())
    .execute(db)
    .await?;
  Ok(result.rows_affected() == 1)
}

fn can_manage(member: Option<&Member>) -> bool {
  member
    .and_then(|m| m.permissions)
    .is_some_and(|p| p.contains(Permissions::MANAGE_GUILD) || p.contains(Permissions::ADMINISTRATOR))
}

/// Whether `user` owns the bot's Discord application. The owner may manage any server's
/// subscriptions with `/subscribe` without having Manage Server there.
async fn is_bot_owner(ctx: &Context, user: UserId) -> bool {
  match ctx.http.get_current_application_info().await {
    Ok(info) => info.owner.is_some_and(|owner| owner.id == user),
    Err(e) => {
      println!("Couldn't get current application info: {e}");
      false
    }
  }
}

/// Manage Server or Administrator in this server, or being the bot owner.
async fn may_manage(ctx: &Context, member: Option<&Member>, user: UserId) -> bool {
  can_manage(member) || is_bot_owner(ctx, user).await
}

fn describe(state: &State, selected: Target, note: Option<&str>) -> String {
  let mut out = String::from("**CTA bot subscriptions**\n");
  for target in Target::all() {
    let place = state
      .channel(target)
      .map_or_else(|| "off".to_string(), |c| format!("<#{c}>"));
    let partial = match target {
      Target::Report(a) if state.partials.contains(&a) => " + partial reports",
      _ => "",
    };
    out.push_str(&format!("{}: {place}{partial}\n", target.label()));
  }
  out.push_str(&format!(
    "\nEditing **{}**. Pick a channel below to turn it on or move it. Changes save as soon as you make them.",
    selected.label()
  ));
  if matches!(selected, Target::Report(_)) {
    out.push_str(
      "\nPartial reports cover the service day so far, and are posted silently at 8 AM, noon and 6 PM.",
    );
  }
  if let Some(note) = note {
    out.push_str("\n\n");
    out.push_str(note);
  }
  out
}

fn components(state: &State, selected: Target) -> Vec<CreateActionRow> {
  let target_menu = CreateSelectMenu::new(
    TARGET_MENU,
    CreateSelectMenuKind::String {
      options: Target::all()
        .into_iter()
        .map(|t| {
          CreateSelectMenuOption::new(t.label(), t.key())
            .description(t.blurb())
            .default_selection(t == selected)
        })
        .collect(),
    },
  )
  .placeholder("What to set up")
  .min_values(1)
  .max_values(1);
  let current = state.channel(selected);
  let channel_menu = CreateSelectMenu::new(
    format!("{CHANNEL_MENU}{}", selected.key()),
    CreateSelectMenuKind::Channel {
      channel_types: Some(vec![ChannelType::Text, ChannelType::News]),
      default_channels: current.map(|c| vec![ChannelId::new(c as u64)]),
    },
  )
  .placeholder(format!("Channel for {}", selected.label().to_lowercase()))
  .min_values(1)
  .max_values(1);
  let off = CreateButton::new(format!("{OFF_BUTTON}{}", selected.key()))
    .label(format!("Turn off {}", selected.label().to_lowercase()))
    .style(ButtonStyle::Danger)
    .disabled(current.is_none());
  let mut buttons = Vec::new();
  // Discord messages have no checkbox component, so this is a button drawn as one.
  if let Target::Report(agency) = selected {
    let mark = if state.partials.contains(&agency) { "☑" } else { "☐" };
    buttons.push(
      CreateButton::new(format!("{PARTIAL_BUTTON}{}", selected.key()))
        .label(format!("{mark} Partial reports"))
        .style(ButtonStyle::Secondary)
        .disabled(current.is_none()),
    );
  }
  buttons.push(off);
  vec![
    CreateActionRow::SelectMenu(target_menu),
    CreateActionRow::SelectMenu(channel_menu),
    CreateActionRow::Buttons(buttons),
  ]
}

fn panel(state: &State, selected: Target, note: Option<&str>) -> CreateInteractionResponseMessage {
  CreateInteractionResponseMessage::new()
    .content(describe(state, selected, note))
    .components(components(state, selected))
}

async fn db_of(ctx: &Context) -> Pool<Postgres> {
  ctx.data.read().await.get::<CTAShared>().expect("no shared data").db.clone()
}

pub async fn run(ctx: &Context, command: &CommandInteraction) -> CreateInteractionResponseMessage {
  let Some(guild) = command.guild_id else {
    return CreateInteractionResponseMessage::new()
      .content("Run this in the server you want to set up.")
      .ephemeral(true);
  };
  if !may_manage(ctx, command.member.as_deref(), command.user.id).await {
    return CreateInteractionResponseMessage::new()
      .content("You need the Manage Server permission to change this.")
      .ephemeral(true);
  }
  match load_state(&db_of(ctx).await, guild).await {
    Ok(state) => panel(&state, Target::Alerts, None).ephemeral(true),
    Err(e) => {
      println!("/subscribe couldn't load state: {e}");
      CreateInteractionResponseMessage::new()
        .content("Couldn't load settings right now.")
        .ephemeral(true)
    }
  }
}

/// Handles the panel's menus and buttons. Always redraws the panel from what is now saved.
pub async fn component(ctx: &Context, c: &ComponentInteraction) -> CreateInteractionResponse {
  let reply = |state: &State, target: Target, note: Option<&str>| {
    CreateInteractionResponse::UpdateMessage(panel(state, target, note))
  };
  let id = c.data.custom_id.as_str();
  // The feed being edited rides in the custom id of the channel menu and the buttons.
  let mut selected = id
    .strip_prefix(CHANNEL_MENU)
    .or_else(|| id.strip_prefix(OFF_BUTTON))
    .or_else(|| id.strip_prefix(PARTIAL_BUTTON))
    .and_then(Target::parse)
    .unwrap_or(Target::Alerts);
  let Some(guild) = c.guild_id else {
    return reply(&State::default(), selected, Some("Run this in a server."));
  };
  let db = db_of(ctx).await;
  let state = match load_state(&db, guild).await {
    Ok(s) => s,
    Err(e) => {
      println!("/subscribe couldn't load state: {e}");
      return reply(&State::default(), selected, Some("Couldn't load settings right now."));
    }
  };
  if !may_manage(ctx, c.member.as_ref(), c.user.id).await {
    return reply(&state, selected, Some("You need the Manage Server permission to change this."));
  }

  let outcome: Result<Option<&str>, String> = match &c.data.kind {
    ComponentInteractionDataKind::StringSelect { values } if id == TARGET_MENU => {
      if let Some(target) = values.first().and_then(|v| Target::parse(v)) {
        selected = target;
      }
      Ok(None)
    }
    ComponentInteractionDataKind::ChannelSelect { values } if id.starts_with(CHANNEL_MENU) => {
      match values.first() {
        None => Ok(None),
        Some(&channel) => set_channel(ctx, &db, guild, selected, channel)
          .await
          .map(|()| Some("Saved.")),
      }
    }
    ComponentInteractionDataKind::Button if id.starts_with(OFF_BUTTON) => {
      turn_off(&db, guild, selected)
        .await
        .map(|()| Some("Turned off."))
        .map_err(|e| e.to_string())
    }
    ComponentInteractionDataKind::Button if id.starts_with(PARTIAL_BUTTON) => match selected {
      Target::Report(agency) => toggle_partial(&db, guild, agency)
        .await
        .map(|saved| Some(if saved { "Saved." } else { "Pick a channel for this report first." }))
        .map_err(|e| e.to_string()),
      Target::Alerts | Target::MetraAlerts => Ok(None),
    },
    _ => Ok(None),
  };
  let note = match outcome {
    Ok(note) => note.map(str::to_string),
    Err(e) => {
      println!("/subscribe couldn't save: {e}");
      Some(e_to_note(&e))
    }
  };
  let state = load_state(&db, guild).await.unwrap_or(state);
  reply(&state, selected, note.as_deref())
}

fn e_to_note(error: &str) -> String {
  // Errors that are the user's to fix are phrased in `set_channel`; anything else is ours.
  if error.starts_with("note:") {
    error.trim_start_matches("note:").trim().to_string()
  } else {
    "Couldn't save that right now.".to_string()
  }
}

/// Checks the bot can post in the channel (by posting a short note there) before saving it.
async fn set_channel(
  ctx: &Context,
  db: &Pool<Postgres>,
  guild: GuildId,
  target: Target,
  channel: ChannelId,
) -> Result<(), String> {
  channel
    .say(
      &ctx.http,
      format!(
        "{} will now be posted in this channel. Use /subscribe to change it.",
        target.label()
      ),
    )
    .await
    .map_err(|_| "note: I can't post in that channel. Give me Send Messages there, or pick another.".to_string())?;
  let name = guild.to_partial_guild(&ctx.http).await.ok().map(|g| g.name);
  save_channel(db, guild, name.as_deref(), target, channel)
    .await
    .map_err(|e| e.to_string())
}

pub fn register() -> CreateCommand {
  CreateCommand::new("subscribe")
    .description("Choose where this server gets CTA and Metra alerts and the daily on-time reports.")
    .contexts(vec![InteractionContext::Guild])
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn describes_a_fresh_server_with_everything_off() {
    let text = describe(&State::default(), Target::Alerts, None);
    assert!(text.contains("CTA alerts: off"));
    assert!(text.contains("Metra alerts: off"));
    assert!(text.contains("Metra daily report: off"));
    assert!(text.contains("Editing **CTA alerts**"));
  }

  #[test]
  fn describes_separate_channels_per_feed() {
    let mut state = State { alerts: Some(42), metra_alerts: Some(9), ..State::default() };
    state.reports.insert(Agency::Metra, 7);
    let text = describe(&state, Target::Report(Agency::Metra), Some("Saved."));
    assert!(text.contains("CTA alerts: <#42>"));
    assert!(text.contains("Metra alerts: <#9>"));
    assert!(text.contains("Metra daily report: <#7>"));
    assert!(text.contains("CTA Rail daily report: off"));
    assert!(text.ends_with("Saved."));
  }

  #[test]
  fn marks_feeds_with_partial_reports() {
    let mut state = State::default();
    state.reports.insert(Agency::Metra, 7);
    state.partials.insert(Agency::Metra);
    let text = describe(&state, Target::Alerts, None);
    assert!(text.contains("Metra daily report: <#7> + partial reports"));
  }

  #[test]
  fn target_keys_round_trip() {
    for t in Target::all() {
      assert_eq!(Target::parse(t.key()), Some(t));
    }
    assert_eq!(Target::parse("nope"), None);
  }

  #[test]
  fn user_fixable_errors_are_shown_and_internal_ones_hidden() {
    assert_eq!(e_to_note("note: I can't post there."), "I can't post there.");
    assert_eq!(e_to_note("connection reset by peer"), "Couldn't save that right now.");
  }
}
