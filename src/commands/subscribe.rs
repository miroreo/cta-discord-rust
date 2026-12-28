//! `/subscribe`: a private setup panel where a server chooses, for each feed, which channel it is
//! posted in: CTA service alerts and the daily on-time report of each agency. The panel edits one
//! feed at a time (picked in the first menu and carried in the other components' custom ids), every
//! change is saved straight away, and the panel is always redrawn from the database.

use std::collections::HashMap;

use serenity::all::{
  ButtonStyle, Channel, ChannelId, ChannelType, CommandInteraction, ComponentInteraction,
  ComponentInteractionDataKind, Context, CreateActionRow, CreateButton, CreateInteractionResponse,
  CreateInteractionResponseMessage, CreateSelectMenu, CreateSelectMenuKind,
  CreateSelectMenuOption, GuildId, InteractionContext, Member, Permissions, ResolvedValue,
};
use serenity::builder::{CreateCommand, CreateCommandOption};
use serenity::model::application::CommandOptionType;
use sqlx::{Pool, Postgres};

use crate::metrics::Agency;
use crate::CTAShared;

const TARGET_MENU: &str = "subscribe:target";
const CHANNEL_MENU: &str = "subscribe:channel:";
const OFF_BUTTON: &str = "subscribe:off:";

/// One thing a server can subscribe to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Target {
  Alerts,
  Report(Agency),
}

impl Target {
  fn all() -> Vec<Target> {
    std::iter::once(Target::Alerts)
      .chain(Agency::ALL.into_iter().map(Target::Report))
      .collect()
  }

  fn key(self) -> &'static str {
    match self {
      Target::Alerts => "alerts",
      Target::Report(a) => a.as_str(),
    }
  }

  fn parse(key: &str) -> Option<Self> {
    if key == "alerts" {
      Some(Target::Alerts)
    } else {
      Agency::parse(key).map(Target::Report)
    }
  }

  fn label(self) -> String {
    match self {
      Target::Alerts => "Service alerts".to_string(),
      Target::Report(a) => format!("{} daily report", a.display_name()),
    }
  }

  fn blurb(self) -> &'static str {
    match self {
      Target::Alerts => "CTA alerts as they are published",
      Target::Report(_) => "Yesterday's on-time performance, posted each morning",
    }
  }
}

/// Where each feed is currently posted; a feed that is off has no channel.
#[derive(Debug, Clone, Default, PartialEq)]
struct State {
  alerts: Option<i64>,
  reports: HashMap<Agency, i64>,
}

impl State {
  fn channel(&self, target: Target) -> Option<i64> {
    match target {
      Target::Alerts => self.alerts,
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
  let rows = sqlx::query_as::<_, (String, i64)>(
    "SELECT agency, channel_id FROM otp_report_channels WHERE guild_id = $1;",
  )
  .bind(guild)
  .fetch_all(db)
  .await?;
  let reports = rows
    .into_iter()
    .filter_map(|(agency, channel)| Agency::parse(&agency).map(|a| (a, channel)))
    .collect();
  Ok(State { alerts, reports })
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
    Target::Report(agency) => {
      // A server that only wants reports isn't subscribed to alerts (has_alerts stays off).
      sqlx::query(
        "INSERT INTO guilds(guild_id, guild_name, has_alerts) VALUES ($1, $2, false)
         ON CONFLICT (guild_id) DO UPDATE SET
           guild_name = COALESCE(EXCLUDED.guild_name, guilds.guild_name);",
      )
      .bind(guild)
      .bind(name)
      .execute(&mut *tx)
      .await?;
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

async fn turn_off(db: &Pool<Postgres>, guild: GuildId, target: Target) -> Result<(), sqlx::Error> {
  let guild = guild.get() as i64;
  match target {
    Target::Alerts => {
      sqlx::query("UPDATE guilds SET has_alerts = false WHERE guild_id = $1;")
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

fn can_manage(member: Option<&Member>) -> bool {
  member
    .and_then(|m| m.permissions)
    .is_some_and(|p| p.contains(Permissions::MANAGE_GUILD) || p.contains(Permissions::ADMINISTRATOR))
}

fn describe(state: &State, selected: Target, note: Option<&str>) -> String {
  let mut out = String::from("**CTA bot subscriptions**\n");
  for target in Target::all() {
    let place = state
      .channel(target)
      .map_or_else(|| "off".to_string(), |c| format!("<#{c}>"));
    out.push_str(&format!("{}: {place}\n", target.label()));
  }
  out.push_str(&format!(
    "\nEditing **{}**. Pick a channel below to turn it on or move it. Changes save as soon as you make them.",
    selected.label()
  ));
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
  vec![
    CreateActionRow::SelectMenu(target_menu),
    CreateActionRow::SelectMenu(channel_menu),
    CreateActionRow::Buttons(vec![off]),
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
  if !can_manage(command.member.as_deref()) {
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

/// Handles the panel's menus and button. Always redraws the panel from what is now saved.
pub async fn component(ctx: &Context, c: &ComponentInteraction) -> CreateInteractionResponse {
  let reply = |state: &State, target: Target, note: Option<&str>| {
    CreateInteractionResponse::UpdateMessage(panel(state, target, note))
  };
  let id = c.data.custom_id.as_str();
  // The feed being edited rides in the custom id of the channel menu and the button.
  let mut selected = id
    .strip_prefix(CHANNEL_MENU)
    .or_else(|| id.strip_prefix(OFF_BUTTON))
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
  if !can_manage(c.member.as_ref()) {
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

/// Whether the command's user owns the bot's Discord application.
async fn is_bot_owner(ctx: &Context, command: &CommandInteraction) -> bool {
  match ctx.http.get_current_application_info().await {
    Ok(info) => info.owner.is_some_and(|owner| owner.id == command.user.id),
    Err(e) => {
      println!("Couldn't get current application info: {e}");
      false
    }
  }
}

fn ephemeral(text: impl Into<String>) -> CreateInteractionResponseMessage {
  CreateInteractionResponseMessage::new().content(text).ephemeral(true)
}

fn parse_id(text: &str) -> Option<u64> {
  text
    .trim()
    .trim_start_matches("<#")
    .trim_end_matches('>')
    .parse::<u64>()
    .ok()
    .filter(|&n| n != 0)
}

/// `/subscribe-for`: the bot owner shows, sets or turns off a feed for any server the bot is in.
pub async fn run_for(ctx: &Context, command: &CommandInteraction) -> CreateInteractionResponseMessage {
  if !is_bot_owner(ctx, command).await {
    return ephemeral("Only the bot owner can use this.");
  }
  let (mut server, mut feed, mut channel, mut off) = (None, None, None, false);
  for option in command.data.options() {
    match (option.name, option.value) {
      ("server", ResolvedValue::String(v)) => server = Some(v),
      ("feed", ResolvedValue::String(v)) => feed = Some(v),
      ("channel", ResolvedValue::String(v)) => channel = Some(v),
      ("off", ResolvedValue::Boolean(v)) => off = v,
      _ => {}
    }
  }
  let Some(guild) = server.and_then(parse_id).map(GuildId::new) else {
    return ephemeral("`server` must be a server ID.");
  };
  let db = db_of(ctx).await;
  let name = match guild.to_partial_guild(&ctx.http).await {
    Ok(g) => g.name,
    Err(_) => return ephemeral("I'm not in that server (or the ID is wrong)."),
  };
  let target = match feed {
    Some(f) => match Target::parse(f) {
      Some(t) => Some(t),
      None => return ephemeral("Unknown feed."),
    },
    None => None,
  };
  if channel.is_some() && off {
    return ephemeral("Give either `channel` or `off`, not both.");
  }
  let mut note = None;
  if channel.is_some() || off {
    let Some(target) = target else {
      return ephemeral("Pick a `feed` to change.");
    };
    if let Some(channel) = channel {
      let Some(channel) = parse_id(channel).map(ChannelId::new) else {
        return ephemeral("`channel` must be a channel ID.");
      };
      match channel.to_channel(&ctx.http).await {
        Ok(Channel::Guild(c)) if c.guild_id == guild => {}
        _ => return ephemeral("That channel isn't in that server."),
      }
      if let Err(e) = set_channel(ctx, &db, guild, target, channel).await {
        return ephemeral(e_to_note(&e));
      }
      println!("owner {} set {} for guild {guild} to {channel}", command.user.id, target.key());
      note = Some(format!("Set {} to <#{channel}>.", target.label()));
    } else {
      if let Err(e) = turn_off(&db, guild, target).await {
        println!("/subscribe-for couldn't save: {e}");
        return ephemeral("Couldn't save that right now.");
      }
      println!("owner {} turned off {} for guild {guild}", command.user.id, target.key());
      note = Some(format!("Turned off {}.", target.label()));
    }
  }
  match load_state(&db, guild).await {
    Ok(state) => ephemeral(describe_for(&name, guild, &state, note.as_deref())),
    Err(e) => {
      println!("/subscribe-for couldn't load state: {e}");
      ephemeral("Couldn't load settings right now.")
    }
  }
}

fn describe_for(name: &str, guild: GuildId, state: &State, note: Option<&str>) -> String {
  let mut out = format!("**{name}** (`{guild}`)\n");
  for t in Target::all() {
    let place = state.channel(t).map_or_else(|| "off".to_string(), |c| format!("<#{c}>"));
    out.push_str(&format!("{}: {place}\n", t.label()));
  }
  if let Some(note) = note {
    out.push('\n');
    out.push_str(note);
  }
  out
}

pub fn register_for() -> CreateCommand {
  let mut feed = CreateCommandOption::new(CommandOptionType::String, "feed", "Which feed to change");
  for t in Target::all() {
    feed = feed.add_string_choice(t.label(), t.key());
  }
  CreateCommand::new("subscribe-for")
    .description("(Admin Command) Show or change another server's subscriptions.")
    .add_option(
      CreateCommandOption::new(CommandOptionType::String, "server", "ID of the server").required(true),
    )
    .add_option(feed)
    .add_option(CreateCommandOption::new(
      CommandOptionType::String,
      "channel",
      "Channel ID in that server to post the feed in",
    ))
    .add_option(CreateCommandOption::new(CommandOptionType::Boolean, "off", "Turn the feed off"))
}

pub fn register() -> CreateCommand {
  CreateCommand::new("subscribe")
    .description("Choose where this server gets CTA service alerts and each agency's daily on-time report.")
    .default_member_permissions(Permissions::MANAGE_GUILD)
    .contexts(vec![InteractionContext::Guild])
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn describes_a_fresh_server_with_everything_off() {
    let text = describe(&State::default(), Target::Alerts, None);
    assert!(text.contains("Service alerts: off"));
    assert!(text.contains("Metra daily report: off"));
    assert!(text.contains("Editing **Service alerts**"));
  }

  #[test]
  fn describes_separate_channels_per_feed() {
    let mut state = State { alerts: Some(42), ..State::default() };
    state.reports.insert(Agency::Metra, 7);
    let text = describe(&state, Target::Report(Agency::Metra), Some("Saved."));
    assert!(text.contains("Service alerts: <#42>"));
    assert!(text.contains("Metra daily report: <#7>"));
    assert!(text.contains("CTA Rail daily report: off"));
    assert!(text.ends_with("Saved."));
  }

  #[test]
  fn owner_summary_names_the_server_and_notes_the_change() {
    let mut state = State::default();
    state.reports.insert(Agency::Metra, 7);
    let text = describe_for("Some Server", GuildId::new(99), &state, Some("Set it."));
    assert!(text.starts_with("**Some Server** (`99`)"));
    assert!(text.contains("Metra daily report: <#7>"));
    assert!(text.contains("Service alerts: off"));
    assert!(text.ends_with("Set it."));
  }

  #[test]
  fn ids_parse_plain_or_as_channel_mentions() {
    assert_eq!(parse_id(" 123 "), Some(123));
    assert_eq!(parse_id("<#456>"), Some(456));
    assert_eq!(parse_id("0"), None);
    assert_eq!(parse_id("abc"), None);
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
