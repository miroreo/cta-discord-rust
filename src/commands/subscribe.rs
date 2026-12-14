//! `/subscribe`: a private setup panel where a server picks a channel and which feeds it gets
//! (CTA service alerts, the daily on-time performance report). Every change in the panel is saved
//! straight away, so no state is kept between interactions: the panel is redrawn from the database.

use serenity::all::{
  ButtonStyle, ChannelId, ChannelType, CommandInteraction, ComponentInteraction,
  ComponentInteractionDataKind, Context, CreateActionRow, CreateButton, CreateInteractionResponse,
  CreateInteractionResponseMessage, CreateSelectMenu, CreateSelectMenuKind,
  CreateSelectMenuOption, GuildId, InteractionContext, Member, Permissions,
};
use serenity::builder::CreateCommand;
use sqlx::{Pool, Postgres};

use crate::CTAShared;

const CHANNEL_MENU: &str = "subscribe:channel";
const FEATURE_MENU: &str = "subscribe:features";
const REMOVE_BUTTON: &str = "subscribe:remove";
const FEATURE_ALERTS: &str = "alerts";
const FEATURE_ONTIME: &str = "ontime";

/// What a server currently receives.
#[derive(Debug, Clone, PartialEq)]
struct State {
  channel: Option<i64>,
  alerts: bool,
  ontime: bool,
}

impl State {
  /// Shown for a server that hasn't set up yet: both feeds on once a channel is chosen.
  fn fresh() -> Self {
    State { channel: None, alerts: true, ontime: true }
  }
}

async fn load_state(db: &Pool<Postgres>, guild: GuildId) -> Result<State, sqlx::Error> {
  let row = sqlx::query_as::<_, (Option<i64>, bool, bool)>(
    "SELECT g.alert_channel, COALESCE(g.has_alerts, false), COALESCE(o.enabled, g.has_alerts, false)
     FROM guilds g LEFT JOIN otp_guilds o ON o.guild_id = g.guild_id
     WHERE g.guild_id = $1;",
  )
  .bind(guild.get() as i64)
  .fetch_optional(db)
  .await?;
  Ok(row.map_or_else(State::fresh, |(channel, alerts, ontime)| State { channel, alerts, ontime }))
}

/// Sets the channel, registering the server if it's new (with the feeds on).
async fn save_channel(
  db: &Pool<Postgres>,
  guild: GuildId,
  name: Option<&str>,
  channel: ChannelId,
  state: &State,
) -> Result<(), sqlx::Error> {
  let mut tx = db.begin().await?;
  sqlx::query(
    "INSERT INTO guilds(guild_id, guild_name, has_alerts, alert_channel) VALUES ($1, $2, $3, $4)
     ON CONFLICT (guild_id) DO UPDATE SET
       alert_channel = EXCLUDED.alert_channel,
       guild_name = COALESCE(EXCLUDED.guild_name, guilds.guild_name);",
  )
  .bind(guild.get() as i64)
  .bind(name)
  .bind(state.alerts)
  .bind(channel.get() as i64)
  .execute(&mut *tx)
  .await?;
  // The report follows the alert channel unless a channel was set by hand; this panel owns it.
  sqlx::query(
    "INSERT INTO otp_guilds(guild_id, channel_id, enabled) VALUES ($1, NULL, $2)
     ON CONFLICT (guild_id) DO UPDATE SET channel_id = NULL;",
  )
  .bind(guild.get() as i64)
  .bind(state.ontime)
  .execute(&mut *tx)
  .await?;
  tx.commit().await
}

async fn save_features(
  db: &Pool<Postgres>,
  guild: GuildId,
  alerts: bool,
  ontime: bool,
) -> Result<(), sqlx::Error> {
  let mut tx = db.begin().await?;
  sqlx::query("UPDATE guilds SET has_alerts = $2 WHERE guild_id = $1;")
    .bind(guild.get() as i64)
    .bind(alerts)
    .execute(&mut *tx)
    .await?;
  sqlx::query(
    "INSERT INTO otp_guilds(guild_id, channel_id, enabled) VALUES ($1, NULL, $2)
     ON CONFLICT (guild_id) DO UPDATE SET enabled = EXCLUDED.enabled;",
  )
  .bind(guild.get() as i64)
  .bind(ontime)
  .execute(&mut *tx)
  .await?;
  tx.commit().await
}

fn can_manage(member: Option<&Member>) -> bool {
  member
    .and_then(|m| m.permissions)
    .is_some_and(|p| p.contains(Permissions::MANAGE_GUILD) || p.contains(Permissions::ADMINISTRATOR))
}

fn on_off(v: bool) -> &'static str {
  if v { "on" } else { "off" }
}

fn describe(state: &State, note: Option<&str>) -> String {
  let channel = state
    .channel
    .map_or_else(|| "not set".to_string(), |c| format!("<#{c}>"));
  let mut out = format!(
    "**Alert subscription**\nChannel: {channel}\nService alerts: **{}**\nDaily on-time report: **{}**",
    on_off(state.alerts),
    on_off(state.ontime)
  );
  if state.channel.is_none() {
    out.push_str("\n\nPick a channel to start. Changes save as soon as you make them.");
  }
  if let Some(note) = note {
    out.push_str("\n\n");
    out.push_str(note);
  }
  out
}

fn components(state: &State) -> Vec<CreateActionRow> {
  let channel_menu = CreateSelectMenu::new(
    CHANNEL_MENU,
    CreateSelectMenuKind::Channel {
      channel_types: Some(vec![ChannelType::Text, ChannelType::News]),
      default_channels: state.channel.map(|c| vec![ChannelId::new(c as u64)]),
    },
  )
  .placeholder("Channel for posts")
  .min_values(1)
  .max_values(1);
  let feature_menu = CreateSelectMenu::new(
    FEATURE_MENU,
    CreateSelectMenuKind::String {
      options: vec![
        CreateSelectMenuOption::new("Service alerts", FEATURE_ALERTS)
          .description("CTA alerts as they are published")
          .default_selection(state.alerts),
        CreateSelectMenuOption::new("Daily on-time report", FEATURE_ONTIME)
          .description("Yesterday's on-time performance, posted each morning")
          .default_selection(state.ontime),
      ],
    },
  )
  .placeholder("What to post")
  .min_values(0)
  .max_values(2);
  let remove = CreateButton::new(REMOVE_BUTTON)
    .label("Unsubscribe")
    .style(ButtonStyle::Danger)
    .disabled(!state.alerts && !state.ontime);
  vec![
    CreateActionRow::SelectMenu(channel_menu),
    CreateActionRow::SelectMenu(feature_menu),
    CreateActionRow::Buttons(vec![remove]),
  ]
}

fn panel(state: &State, note: Option<&str>) -> CreateInteractionResponseMessage {
  CreateInteractionResponseMessage::new()
    .content(describe(state, note))
    .components(components(state))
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
    Ok(state) => panel(&state, None).ephemeral(true),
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
  let reply = |state: &State, note: Option<&str>| {
    CreateInteractionResponse::UpdateMessage(panel(state, note))
  };
  let Some(guild) = c.guild_id else {
    return reply(&State::fresh(), Some("Run this in a server."));
  };
  let db = db_of(ctx).await;
  let state = match load_state(&db, guild).await {
    Ok(s) => s,
    Err(e) => {
      println!("/subscribe couldn't load state: {e}");
      return reply(&State::fresh(), Some("Couldn't load settings right now."));
    }
  };
  if !can_manage(c.member.as_ref()) {
    return reply(&state, Some("You need the Manage Server permission to change this."));
  }

  let outcome: Result<Option<&str>, String> = match (&c.data.kind, c.data.custom_id.as_str()) {
    (ComponentInteractionDataKind::ChannelSelect { values }, CHANNEL_MENU) => match values.first() {
      None => Ok(None),
      Some(&channel) => set_channel(ctx, &db, guild, channel, &state).await.map(|()| Some("Saved.")),
    },
    (ComponentInteractionDataKind::StringSelect { values }, FEATURE_MENU) => {
      if state.channel.is_none() {
        Ok(Some("Pick a channel first."))
      } else {
        let alerts = values.iter().any(|v| v == FEATURE_ALERTS);
        let ontime = values.iter().any(|v| v == FEATURE_ONTIME);
        save_features(&db, guild, alerts, ontime)
          .await
          .map(|()| Some("Saved."))
          .map_err(|e| e.to_string())
      }
    }
    (ComponentInteractionDataKind::Button, REMOVE_BUTTON) => {
      if state.channel.is_none() {
        Ok(None)
      } else {
        save_features(&db, guild, false, false)
          .await
          .map(|()| Some("Unsubscribed. Pick a feature above to start again."))
          .map_err(|e| e.to_string())
      }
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
  reply(&state, note.as_deref())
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
  channel: ChannelId,
  state: &State,
) -> Result<(), String> {
  channel
    .say(
      &ctx.http,
      "This channel is now set up for CTA bot posts. Use /subscribe to change it.",
    )
    .await
    .map_err(|_| "note: I can't post in that channel. Give me Send Messages there, or pick another.".to_string())?;
  let name = guild.to_partial_guild(&ctx.http).await.ok().map(|g| g.name);
  save_channel(db, guild, name.as_deref(), channel, state)
    .await
    .map_err(|e| e.to_string())
}

pub fn register() -> CreateCommand {
  CreateCommand::new("subscribe")
    .description("Set up this server to receive CTA service alerts and the daily on-time report.")
    .default_member_permissions(Permissions::MANAGE_GUILD)
    .contexts(vec![InteractionContext::Guild])
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn describes_a_fresh_server_and_prompts_for_a_channel() {
    let text = describe(&State::fresh(), None);
    assert!(text.contains("Channel: not set"));
    assert!(text.contains("Pick a channel"));
  }

  #[test]
  fn describes_a_configured_server() {
    let state = State { channel: Some(42), alerts: true, ontime: false };
    let text = describe(&state, Some("Saved."));
    assert!(text.contains("<#42>"));
    assert!(text.contains("Service alerts: **on**"));
    assert!(text.contains("Daily on-time report: **off**"));
    assert!(text.ends_with("Saved."));
  }

  #[test]
  fn user_fixable_errors_are_shown_and_internal_ones_hidden() {
    assert_eq!(e_to_note("note: I can't post there."), "I can't post there.");
    assert_eq!(e_to_note("connection reset by peer"), "Couldn't save that right now.");
  }
}
