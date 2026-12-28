use crate::metrics::report::{full_report, image_report, Period};
use crate::metrics::Agency;
use crate::CTAShared;
use serenity::all::{
  CommandOptionType, Context, CreateAttachment, CreateCommandOption, CreateEmbed,
  CreateInteractionResponseMessage,
};
use serenity::builder::CreateCommand;
use serenity::model::application::{ResolvedOption, ResolvedValue};

fn string_option<'a>(options: &'a [ResolvedOption<'a>], name: &str) -> Option<&'a str> {
  options.iter().find_map(|o| match (&o.value, o.name == name) {
    (ResolvedValue::String(s), true) => Some(*s),
    _ => None,
  })
}

pub async fn run<'a>(
  ctx: &Context,
  options: &'a [ResolvedOption<'a>],
) -> CreateInteractionResponseMessage {
  let Some(agency) = string_option(options, "agency").and_then(Agency::parse) else {
    return CreateInteractionResponseMessage::new().content("Unknown agency.");
  };
  let period = string_option(options, "period")
    .and_then(Period::parse)
    .unwrap_or(Period::Today);

  let db = {
    let data = ctx.data.read().await;
    data.get::<CTAShared>().expect("no shared data").db.clone()
  };
  let (from, to) = period.date_range();
  match image_report(&db, agency, from, to, period.label()).await {
    Ok(Some(image)) => {
      let file = CreateAttachment::bytes(image.png, format!("{}.png", agency.as_str()))
        .description(image.summary);
      let response = CreateInteractionResponseMessage::new().add_file(file);
      return match image.headway_note {
        Some(note) => response.content(note),
        None => response,
      };
    }
    Ok(None) => {}
    Err(e) => {
      println!("/ontime query failed: {e}");
      return CreateInteractionResponseMessage::new().content("Couldn't load metrics right now.");
    }
  }
  // No observations, or the image couldn't be drawn: fall back to text.
  match full_report(&db, agency, from, to).await {
    Ok(text) => CreateInteractionResponseMessage::new().embed(
      CreateEmbed::new()
        .title(format!("{} on-time performance", agency.display_name()))
        .description(text.unwrap_or_else(|| "No observations recorded for this period.".to_string()))
        .footer(serenity::all::CreateEmbedFooter::new(format!(
          "{} · estimated from realtime data vs. the schedule",
          period.label()
        ))),
    ),
    Err(e) => {
      println!("/ontime query failed: {e}");
      CreateInteractionResponseMessage::new().content("Couldn't load metrics right now.")
    }
  }
}

pub fn register() -> CreateCommand {
  let mut agency = CreateCommandOption::new(CommandOptionType::String, "agency", "Transit agency")
    .required(true);
  for a in Agency::ALL {
    agency = agency.add_string_choice(a.display_name(), a.as_str());
  }
  let period = CreateCommandOption::new(CommandOptionType::String, "period", "Time period")
    .add_string_choice("Today", "today")
    .add_string_choice("Yesterday", "yesterday")
    .add_string_choice("Last 7 days", "7d")
    .add_string_choice("Last 30 days", "30d");
  CreateCommand::new("ontime")
    .description("On-time performance, estimated from realtime data vs. the schedule.")
    .add_option(agency)
    .add_option(period)
    .add_integration_type(serenity::all::InstallationContext::Guild)
    .add_integration_type(serenity::all::InstallationContext::User)
}
