use std::{collections::HashMap, sync::Arc, time::Duration};

use crate::dathost::DathostClient;
use crate::utils::clear_queue;
use crate::{
    utils::{get_api_client, list_teams, reset_draft, user_in_queue, Stats},
    Config, Context, Draft, State,
};
use anyhow::{anyhow, Result};
use poise::{
    command,
    serenity_prelude::{ButtonStyle, InteractionResponseType, ReactionType, User},
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serenity::{
    builder::{CreateActionRow, CreateButton, CreateSelectMenu, CreateSelectMenuOption},
    futures::StreamExt,
    model::application::interaction::message_component::MessageComponentInteraction,
    utils::MessageBuilder,
};
use steamid::{AccountType, Instance, SteamId, Universe};

trait ParseWithDefaults: Sized {
    fn parse<S: AsRef<str>>(value: S) -> Result<Self>;
}

impl ParseWithDefaults for SteamId {
    fn parse<S: AsRef<str>>(value: S) -> Result<Self> {
        let mut steamid =
            SteamId::parse_steam2id(value, AccountType::Individual, Instance::Desktop)?;
        steamid.set_universe(Universe::Public);
        Ok(steamid)
    }
}
#[derive(Serialize, Deserialize, Debug)]
pub struct MatchTeam {
    name: String,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct MatchSettings {
    map: String,
    password: String,
    connect_time: i32,
    match_begin_countdown: i32,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct MatchWebhooks {
    match_end_url: Option<String>,
    authorization_header: String,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct StartMatch {
    game_server_id: String,
    team1: MatchTeam,
    team2: MatchTeam,
    players: Vec<Player>,
    settings: MatchSettings,
    webhooks: MatchWebhooks,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServerInfoResponse {
    pub game: Option<String>,
    pub id: String,
    pub ip: String,
    pub ports: Ports,
    pub location: Option<String>,
    pub custom_domain: Option<String>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Ports {
    pub game: i64,
    pub gotv: i64,
}

enum Team {
    Team1,
    Team2,
}
impl Team {
    fn to_string(&self) -> String {
        match &self {
            Team::Team1 => "team1".to_string(),
            Team::Team2 => "team2".to_string(),
        }
    }
}
#[derive(Serialize, Deserialize, Debug)]
struct Player {
    pub steam_id_64: String,
    pub team: String,
}
#[command(
    slash_command,
    guild_only,
    description_localized("en-US", "Start scrim setup")
)]
pub(crate) async fn start(context: Context<'_>) -> Result<()> {
    let in_queue = user_in_queue(&context, None).await?;
    if !in_queue {
        return Ok(());
    }

    let queue = context.data().user_queue.lock().await.clone();
    let team_size = context.data().team_size.lock().await.clone();
    let max_queue_size = (team_size * 2).into();
    if queue.len() < max_queue_size {
        context
            .send(|m| m.ephemeral(true).content("The queue is not full yet"))
            .await?;
        return Ok(());
    }

    {
        let mut state = context.data().state.lock().await;
        if *state != State::Queue {
            context
                .send(|m| m.ephemeral(true).content("Setup has already started"))
                .await?;
            return Ok(());
        }
        *state = State::Ready;
    }
    let content = list_ready(&context).await?;

    let msg = context
        .send(|m| {
            m.content(content)
                .components(|c| c.add_action_row(create_ready_check_action_row()))
        })
        .await?;

    let mut cib = msg
        .message()
        .await?
        .await_component_interactions(&context)
        .timeout(Duration::from_secs(60 * 3))
        .build();
    loop {
        let opt = cib.next().await;
        match opt {
            Some(mci) => {
                let completed = handle_ready(&context, &mci).await?;
                if completed {
                    break;
                }
            }
            None => {
                msg.edit(context, |m| {
                    m.content("Start process timed out. Start again when all users are present using `/start`")
                        .components(|c| c)
                }).await?;
                reset_draft(&context).await?;
                return Ok(());
            }
        }
    }
    {
        let mut state = context.data().state.lock().await;
        *state = State::MapPick;
    }
    let map_list = context.data().maps.lock().await.clone();
    msg.edit(context, |f| {
        f.content("Map vote phase: vote for 1 or more maps")
            .components(|c| {
                c.add_action_row(create_map_action_row(map_list.clone()))
                    .add_action_row(create_map_vote_action_row())
            })
    })
    .await?;

    let mut cib = msg
        .message()
        .await?
        .await_component_interactions(&context)
        .timeout(Duration::from_secs(60))
        .build();
    loop {
        let opt = cib.next().await;
        match opt {
            Some(mci) => {
                handle_map_pick(&context, &mci).await?;
            }
            None => {
                break;
            }
        }
    }
    let selected_map = calc_selected_map(&context).await?;
    {
        let mut draft = context.data().draft.lock().await;
        draft.selected_map = selected_map.clone();
    };
    {
        let mut state = context.data().state.lock().await;
        *state = State::DraftTypePick;
    }
    msg.edit(context, |m| {
        m.components(|c| c.add_action_row(create_draft_type_action_row()))
            .content(format!(
                "Map vote has concluded. `{}` will be played.\n\nSelect draft option:",
                selected_map
            ))
    })
    .await?;
    let mut cib = msg
        .message()
        .await?
        .await_component_interactions(&context)
        .timeout(Duration::from_secs(60 * 10))
        .build();
    while let Some(mci) = cib.next().await {
        let in_queue = user_in_queue(&context, Some(&mci)).await?;
        if !in_queue {
            return Ok(());
        }
        let state = context.data().state.lock().await.clone();
        match state {
            State::CaptainPick => handle_captain_pick(&context, &mci).await?,
            State::DraftTypePick => handle_draft_type(&context, &mci).await?,
            State::Draft => handle_draft(&context, &mci).await?,
            State::SidePick => {
                let completed = handle_sidepick(&context, &mci).await?;
                if completed {
                    break;
                }
            }
            _ => return Err(anyhow!("Something went wrong")),
        };
    }

    start_server(&context).await?;

    Ok(())
}

async fn handle_ready(context: &Context<'_>, mci: &MessageComponentInteraction) -> Result<bool> {
    {
        let mut queue = context.data().ready_queue.lock().await;
        match mci.data.custom_id.as_str() {
            "ready" => {
                queue.push(mci.user.clone());
            }
            "unready" => {
                if let Some(pos) = queue.iter().position(|u| u.id == mci.user.id) {
                    queue.remove(pos);
                }
            }
            _ => return Err(anyhow!("Unable to parse ready button response")),
        };
    };
    let content = list_ready(context).await?;
    mci.create_interaction_response(&context, |r| {
        r.kind(InteractionResponseType::UpdateMessage)
            .interaction_response_data(|d| d.content(content))
    })
    .await?;
    let ready_queue = context.data().ready_queue.lock().await.clone();
    let user_queue = context.data().user_queue.lock().await.clone();
    if ready_queue.len() != user_queue.len() {
        return Ok(false);
    }
    Ok(true)
}

async fn list_ready(context: &Context<'_>) -> Result<String> {
    let ready_queue = context.data().ready_queue.lock().await.clone();
    let queue = context.data().user_queue.lock().await.clone();
    let ready_list: String = queue
        .into_iter()
        .map(|u| {
            let is_ready = if ready_queue.contains(&u) { '✔' } else { ' ' };
            format!("{} {} \n", is_ready, u)
        })
        .collect();
    Ok(MessageBuilder::new()
        .push_line("Ready check:")
        .push_line(ready_list)
        .build())
}

async fn handle_sidepick(context: &Context<'_>, mci: &MessageComponentInteraction) -> Result<bool> {
    let draft = context.data().draft.lock().await.clone();
    if mci.user != draft.captain_b.unwrap() {
        mci.create_interaction_response(context, |m| {
            m.interaction_response_data(|d| {
                d.ephemeral(true)
                    .content("You are not the captain of the team picking sides")
            })
        })
        .await?;
        return Ok(false);
    }
    let option = &mci.data.custom_id;
    {
        let mut draft = context.data().draft.lock().await;
        draft.team_b_start_side = option.clone();
    };
    mci.create_interaction_response(&context, |r| {
        r.kind(InteractionResponseType::UpdateMessage)
            .interaction_response_data(|d| d.components(|c| c))
    })
    .await?;
    Ok(true)
}

async fn handle_draft(context: &Context<'_>, mci: &MessageComponentInteraction) -> Result<()> {
    let draft = context.data().draft.lock().await.clone();
    if draft.current_picker.is_none() {
        {
            let mut draft = context.data().draft.lock().await;
            draft.current_picker = draft.captain_a.clone();
        }
    }
    if mci.user.id != draft.current_picker.unwrap().id {
        mci.create_interaction_response(context, |m| {
            m.interaction_response_data(|d| {
                d.ephemeral(true)
                    .content("You are not the current draft picker")
            })
        })
        .await?;
        return Ok(());
    }
    let user_id = mci.data.values.get(0).unwrap();
    let user_id = user_id.parse::<u64>()?;
    let queue = context.data().user_queue.lock().await.clone();
    let user = queue.iter().find(|u| u.id.0 == user_id).unwrap().clone();
    let action_msg = MessageBuilder::new()
        .mention(&mci.user)
        .push(" picked ")
        .mention(&user)
        .build();
    let draft = {
        let mut draft = context.data().draft.lock().await;
        if draft.captain_a.as_ref().unwrap().id == mci.user.id {
            draft.team_a.push(user);
            draft.current_picker = draft.captain_b.clone();
        } else {
            draft.team_b.push(user);
            draft.current_picker = draft.captain_a.clone();
        }
        draft.clone()
    };
    let team_names = context.data().team_names.lock().await.clone();
    if draft.team_a.len() + draft.team_b.len() != queue.len() {
        let resp = MessageBuilder::new()
            .push_line(action_msg)
            .push_line("")
            .push_line(list_teams(&draft, &team_names))
            .push("It is ")
            .mention(&draft.current_picker.unwrap())
            .push(" turn to pick:")
            .build();
        let remaining_users = get_remaining_users(context).await?;
        mci.create_interaction_response(&context, |r| {
            r.kind(InteractionResponseType::UpdateMessage)
                .interaction_response_data(|d| {
                    d.content(resp)
                        .components(|c| c.add_action_row(create_user_action_row(remaining_users)))
                })
        })
        .await?;
        return Ok(());
    }
    let team_names = context.data().team_names.lock().await.clone();
    init_sidepick_state(context, mci, Some(list_teams(&draft, &team_names))).await?;
    Ok(())
}

async fn init_sidepick_state(
    context: &Context<'_>,
    mci: &MessageComponentInteraction,
    msg_prefix: Option<String>,
) -> Result<()> {
    {
        let mut state = context.data().state.lock().await;
        *state = State::SidePick;
    }
    let draft = context.data().draft.lock().await.clone();
    let resp = MessageBuilder::new()
        .push_line(msg_prefix.unwrap_or(String::new()))
        .push_line("")
        .mention(&draft.captain_b.unwrap())
        .push(" select starting side on `")
        .push(draft.selected_map)
        .push("`")
        .build();
    mci.create_interaction_response(&context, |r| {
        r.kind(InteractionResponseType::UpdateMessage)
            .interaction_response_data(|d| {
                d.content(resp)
                    .components(|c| c.add_action_row(create_sidepick_action_row()))
            })
    })
    .await?;
    Ok(())
}

async fn get_remaining_users(context: &Context<'_>) -> Result<Vec<User>> {
    let draft = context.data().draft.lock().await.clone();
    let remaining_users: Vec<User> = context
        .data()
        .user_queue
        .lock()
        .await
        .clone()
        .into_iter()
        .filter(|user| !draft.team_a.contains(user) && !draft.team_b.contains(user))
        .collect();
    Ok(remaining_users)
}

async fn calc_selected_map(context: &Context<'_>) -> Result<String> {
    let votes = context.data().draft.lock().await.clone().map_votes;
    let vote_map = votes
        .into_values()
        .fold(HashMap::<String, i32>::new(), |mut accum, item| {
            for m in item {
                if let Some(c) = accum.get(&m) {
                    let nc = c + 1;
                    accum.insert(m, nc);
                } else {
                    accum.insert(m, 1);
                }
            }
            accum
        });
    let Some(max) = vote_map.values().max() else {
        return Err(anyhow!("No map votes were submitted"));
    };
    let max_maps: Vec<String> = vote_map
        .iter()
        .filter(|item| item.1 >= max)
        .map(|item| item.0.clone())
        .collect();
    if max_maps.len() == 1 {
        return Ok(max_maps.first().unwrap().to_string());
    }

    let map = &max_maps
        .get(rand::thread_rng().gen_range(0..max_maps.len()))
        .unwrap();

    Ok(map.to_string())
}

async fn handle_draft_type(
    context: &Context<'_>,
    mci: &Arc<MessageComponentInteraction>,
) -> Result<()> {
    let option = &mci.data.custom_id;
    {
        let mut state = context.data().state.lock().await;
        match option.as_str() {
            "autodraft" => {
                handle_autodraft(context, mci).await?;
            }
            "manualdraft" => {
                *state = State::CaptainPick;
                mci.create_interaction_response(&context, |r| {
                    r.kind(InteractionResponseType::UpdateMessage)
                        .interaction_response_data(|d| {
                            d.content(
                                "Manual draft selected, 2 players must volunteer to be captains:",
                            )
                            .components(|c| c.add_action_row(create_captain_action_row()))
                        })
                })
                .await?;
            }
            _ => return Err(anyhow!("invalid draft type")),
        }
    }
    Ok(())
}

fn create_captain_action_row() -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut captain_button = CreateButton::default();
    captain_button.custom_id("captain");
    captain_button.label("Become Captain");
    captain_button.style(ButtonStyle::Success);
    captain_button.emoji('🎖');
    ar.add_button(captain_button);
    ar
}

pub async fn handle_map_pick(
    context: &Context<'_>,
    mci: &Arc<MessageComponentInteraction>,
) -> Result<()> {
    let in_queue = user_in_queue(context, Some(mci)).await?;
    if !in_queue {
        return Ok(());
    }

    if mci.data.custom_id != "vote" {
        let maps_selected = &mci.data.values;
        {
            let mut draft = context.data().draft.lock().await;
            draft
                .map_votes
                .insert(mci.user.clone(), maps_selected.clone());
        };
    }

    if mci.data.custom_id == "vote" {
        mci.create_interaction_response(context, |r| {
            r.kind(InteractionResponseType::ChannelMessageWithSource)
                .interaction_response_data(|d| d.ephemeral(true).content("Map vote submitted"))
        })
        .await?;
    } else {
        mci.create_interaction_response(context, |r| {
            r.kind(InteractionResponseType::DeferredUpdateMessage)
                .interaction_response_data(|d| d)
        })
        .await?;
    }

    Ok(())
}

pub fn create_map_action_row(map_list: Vec<String>) -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut menu = CreateSelectMenu::default();
    menu.custom_id("map_select");
    menu.placeholder("Pick maps");
    let map_len = map_list.len();
    let mut options = Vec::new();
    for map_name in map_list {
        options.push(create_menu_option(
            &map_name,
            &map_name.to_ascii_lowercase(),
        ))
    }
    menu.options(|f| f.set_options(options));
    menu.min_values(1);
    menu.max_values(map_len.try_into().unwrap());
    ar.add_select_menu(menu);
    ar
}
pub fn create_map_vote_action_row() -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut button = CreateButton::default();
    button.label("Vote");
    button.style(ButtonStyle::Success);
    button.custom_id("vote");
    ar.add_button(button);
    ar
}
pub fn create_user_action_row(user_list: Vec<User>) -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut menu = CreateSelectMenu::default();
    menu.custom_id("user_select");
    menu.placeholder("Pick user");
    let options: Vec<CreateSelectMenuOption> = user_list
        .iter()
        .map(|u| create_menu_option(&u.name, &u.id.0.to_string()))
        .collect();
    menu.options(|f| f.set_options(options));
    ar.add_select_menu(menu);
    ar
}

pub fn create_menu_option(label: &str, value: &str) -> CreateSelectMenuOption {
    let mut opt = CreateSelectMenuOption::default();
    // This is what will be shown to the user
    opt.label(label);
    // This is used to identify the selected value
    opt.value(value.to_ascii_lowercase());
    opt
}

pub fn create_draft_type_action_row() -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut autodraft_button = CreateButton::default();
    autodraft_button.custom_id("autodraft");
    autodraft_button.label("Auto Draft");
    autodraft_button.style(ButtonStyle::Primary);
    autodraft_button.disabled(true);
    autodraft_button.emoji('🤖');
    let mut manual_button = CreateButton::default();
    manual_button.custom_id("manualdraft");
    manual_button.label("Manual Draft");
    manual_button.style(ButtonStyle::Secondary);
    manual_button.emoji('⚙');
    ar.add_button(autodraft_button);
    ar.add_button(manual_button);
    ar
}

pub fn create_sidepick_action_row() -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut ct_button = CreateButton::default();
    ct_button.custom_id("ct");
    ct_button.label("Counter-Terrorist");
    ct_button.emoji('🚨');
    ct_button.style(ButtonStyle::Primary);
    let mut t_button = CreateButton::default();
    t_button.custom_id("t");
    t_button.label("Terrorist");
    t_button.style(ButtonStyle::Secondary);
    t_button.emoji('💣');
    ar.add_button(ct_button);
    ar.add_button(t_button);
    ar
}

pub fn create_ready_check_action_row() -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    let mut ready_button = CreateButton::default();
    ready_button.custom_id("ready");
    ready_button.label("Ready");
    ready_button.style(ButtonStyle::Success);
    let mut unready_button = CreateButton::default();
    unready_button.custom_id("unready");
    unready_button.label("Unready");
    unready_button.style(ButtonStyle::Danger);
    ar.add_button(ready_button);
    ar.add_button(unready_button);
    ar
}

async fn handle_captain_pick(
    context: &Context<'_>,
    mci: &MessageComponentInteraction,
) -> Result<()> {
    let in_queue = user_in_queue(&context, Some(&mci)).await?;
    if !in_queue {
        return Ok(());
    }
    let draft = context.data().draft.lock().await.clone();
    if let Some(user) = &draft.captain_a {
        if user.id == mci.user.id {
            mci.create_interaction_response(context, |m| {
                m.interaction_response_data(|d| {
                    d.ephemeral(true).content("You are already a captain")
                })
            })
            .await?;
            return Ok(());
        }
    }
    if let Some(user) = &draft.captain_b {
        if user.id == mci.user.id {
            mci.create_interaction_response(context, |m| {
                m.interaction_response_data(|d| {
                    d.ephemeral(true).content("You are already a captain")
                })
            })
            .await?;
            return Ok(());
        }
    }
    let draft = {
        let mut draft = context.data().draft.lock().await;
        match draft.captain_a {
            Some(_) => {
                draft.captain_b = Some(mci.user.clone());
                draft.team_b.push(mci.user.clone());
            }
            None => {
                draft.captain_a = Some(mci.user.clone());
                draft.team_a.push(mci.user.clone());
                draft.current_picker = Some(mci.user.clone())
            }
        }
        draft.clone()
    };
    if draft.captain_a.is_none() || draft.captain_b.is_none() {
        mci.create_interaction_response(&context, |r| {
            r.kind(InteractionResponseType::UpdateMessage)
                .interaction_response_data(|d| {
                    d.content(
                        MessageBuilder::new()
                            .mention(&mci.user)
                            .push(" is a captain, 1 more player must volunteer to be captain:")
                            .build(),
                    )
                })
        })
        .await?;
        return Ok(());
    }

    let queue = context.data().user_queue.lock().await.clone().len();
    if draft.team_a.len() + draft.team_b.len() == queue {
        init_sidepick_state(context, mci, None).await?;
        return Ok(());
    }
    {
        let mut state = context.data().state.lock().await;
        *state = State::Draft;
    }
    let team_names = context.data().team_names.lock().await.clone();
    let resp = MessageBuilder::new()
        .push_line("Draft phase starting.")
        .push_line(list_teams(&draft, &team_names))
        .push("It is ")
        .mention(&draft.current_picker.unwrap())
        .push(" turn to pick")
        .build();
    let remaining_users = get_remaining_users(context).await?;
    mci.create_interaction_response(&context, |r| {
        r.kind(InteractionResponseType::UpdateMessage)
            .interaction_response_data(|d| {
                d.content(resp)
                    .components(|c| c.add_action_row(create_user_action_row(remaining_users)))
            })
    })
    .await?;

    Ok(())
}

async fn handle_autodraft(
    context: &Context<'_>,
    mci: &Arc<MessageComponentInteraction>,
) -> Result<()> {
    let user_queue = context.data().user_queue.lock().await.clone();
    let steam_ids = context.data().steam_id_cache.lock().await.clone();
    let mut user_queue_steamids: HashMap<u64, String> = HashMap::new();
    let mut user_queue_user_ids: HashMap<String, u64> = HashMap::new();
    for user in user_queue.iter() {
        let mut steamid = steam_ids.get(user.id.as_u64()).unwrap().to_string();
        steamid = steamid.replacen("STEAM_0", "STEAM_1", 1);
        user_queue_steamids.insert(*user.id.as_u64(), steamid.clone());
        user_queue_user_ids.insert(steamid.clone(), *user.id.as_u64());
    }
    let steamids: String = user_queue_steamids
        .into_values()
        .map(|s| format!("{},", s))
        .collect();

    let config = context.data().config.clone();
    let Some(scrimbot_api_config) = config.scrimbot_api_config else {
        context.send(|m| m.ephemeral(true).content("Sorry, the scrimbot-api user/password has not been configured. This option is unavailable.")).await?;
        return Ok(());
    };

    let client = get_api_client(&scrimbot_api_config);

    let resp = client
        .get(&format!(
            "{}/stats",
            scrimbot_api_config.scrimbot_api_url.clone()
        ))
        .query(&[("steamids", &steamids), ("option", &"players".to_string())])
        .send()
        .await
        .unwrap();
    if resp.status() != 200 {
        let error = format!(
            "HTTP error on /api/stats with following params: steamids: {}, option: players",
            &steamids
        );
        return Err(anyhow!(error));
    }
    let content = resp.text().await.unwrap();
    let stats: Vec<Stats> = serde_json::from_str(&content).unwrap();
    if stats.is_empty() {
        mci.create_interaction_response(&context, |r| {
            r.kind(InteractionResponseType::ChannelMessageWithSource)
                .interaction_response_data(|d| {
                    d.ephemeral(true)
                        .content("No statistics found for any players, please use another option")
                })
        })
        .await?;
        return Ok(());
    }
    if stats.len() < 2 {
        mci.create_interaction_response(&context, |r| {
            r.kind(InteractionResponseType::ChannelMessageWithSource)
                .interaction_response_data(
                    |d: &mut serenity::builder::CreateInteractionResponseData| {
                        d.ephemeral(true).content(
                        "Unable to find stats for at least 2 players. Please use another option",
                    )
                    },
                )
        })
        .await?;
        return Ok(());
    }
    let captain_a_user = user_queue
        .iter()
        .find(|user| {
            user.id.as_u64()
                == user_queue_user_ids
                    .get(&stats.get(0).unwrap().steamId)
                    .unwrap()
        })
        .unwrap();
    let captain_b_user = user_queue
        .iter()
        .find(|user| {
            user.id.as_u64()
                == user_queue_user_ids
                    .get(&stats.get(1).unwrap().steamId)
                    .unwrap()
        })
        .unwrap();
    let draft = {
        let mut draft = context.data().draft.lock().await.clone();
        draft.captain_a = Some(captain_a_user.clone());
        draft.team_a.push(captain_a_user.clone());
        draft.captain_b = Some(captain_b_user.clone());
        draft.team_b.push(captain_b_user.clone());
        draft.current_picker = Some(draft.captain_b.as_ref().unwrap().clone());
        for i in 2..stats.len() {
            if i % 2 == 0 {
                draft.team_b.push(
                    user_queue
                        .iter()
                        .find(|user| {
                            user.id.as_u64()
                                == user_queue_user_ids
                                    .get(&stats.get(i).unwrap().steamId)
                                    .unwrap()
                        })
                        .unwrap()
                        .clone(),
                );
                draft.current_picker = Some(draft.captain_a.as_ref().unwrap().clone())
            } else {
                draft.team_a.push(
                    user_queue
                        .iter()
                        .find(|user| {
                            user.id.as_u64()
                                == user_queue_user_ids
                                    .get(&stats.get(i).unwrap().steamId)
                                    .unwrap()
                        })
                        .unwrap()
                        .clone(),
                );
                draft.current_picker = Some(draft.captain_b.as_ref().unwrap().clone())
            }
        }
        draft.clone()
    };
    let team_names = context.data().team_names.lock().await.clone();
    if draft.team_a.len() + draft.team_b.len() != user_queue.len() {
        {
            let mut state = context.data().state.lock().await;
            *state = State::Draft;
        }
        let teams_str = list_teams(&draft, &team_names);
        let remaining_users = get_remaining_users(context).await?;
        let resp= MessageBuilder::new()
            .push("Unable to find stats for all players. Continue draft and pick the remaining players manually.\n\n")
            .push(teams_str)
            .push("\nIt is ")
            .mention(&draft.current_picker.clone().unwrap())
            .push(" turn to pick")
            .build();
        mci.create_interaction_response(&context, |r| {
            r.kind(InteractionResponseType::UpdateMessage)
                .interaction_response_data(|d| {
                    d.content(resp)
                        .components(|c| c.add_action_row(create_user_action_row(remaining_users)))
                })
        })
        .await?;
        return Ok(());
    }

    let teams_str = list_teams(&draft, &team_names);
    init_sidepick_state(context, mci, Some(teams_str)).await?;

    Ok(())
}

fn resolve_team_names(draft: &Draft, team_names: &HashMap<u64, String>) -> (String, String) {
    let captain_a = draft.captain_a.as_ref().unwrap();
    let captain_b = draft.captain_b.as_ref().unwrap();
    let default_team_a_name = format!("Team {}", captain_a.name);
    let default_team_b_name = format!("Team {}", captain_b.name);
    let team_a_name = team_names
        .get(captain_a.id.as_u64())
        .cloned()
        .unwrap_or(default_team_a_name);
    let team_b_name = team_names
        .get(captain_b.id.as_u64())
        .cloned()
        .unwrap_or(default_team_b_name);
    (team_a_name, team_b_name)
}

/// Returns `(ct_team_name, t_team_name)` based on captain B's starting side pick.
fn resolve_starting_sides(draft: &Draft, team_names: &HashMap<u64, String>) -> (String, String) {
    let (team_a_name, team_b_name) = resolve_team_names(draft, team_names);
    if draft.team_b_start_side == "t" {
        (team_a_name, team_b_name)
    } else {
        (team_b_name, team_a_name)
    }
}

fn format_setup_summary(
    draft: &Draft,
    team_names: &HashMap<u64, String>,
    server_url: Option<&str>,
    post_setup_msg: Option<&str>,
) -> String {
    let (ct_team, t_team) = resolve_starting_sides(draft, team_names);
    let mut msg = MessageBuilder::new();
    msg.push_line(list_teams(draft, team_names))
        .push_line(format!("Map: `{}`", &draft.selected_map))
        .push_line(format!(
            "**Starting Sides:** {} (CT) vs {} (T)",
            ct_team, t_team
        ));
    if let Some(url) = server_url.map(str::trim).filter(|s| !s.is_empty()) {
        msg.push_line(format!("**Connect:** ||`connect {}`||", url));
    }
    if let Some(post_msg) = post_setup_msg.map(str::trim).filter(|s| !s.is_empty()) {
        msg.push_line("").push_line(post_msg);
    }
    msg.build()
}

async fn move_teams_to_channels(context: &Context<'_>, config: &Config, draft: &Draft) {
    if config.discord.team_a_channel_id.is_none() && config.discord.team_b_channel_id.is_none() {
        return;
    }
    let Some(guild) = context.partial_guild().await else {
        return;
    };
    for (channel_id, team) in [
        (config.discord.team_a_channel_id, &draft.team_a),
        (config.discord.team_b_channel_id, &draft.team_b),
    ] {
        if let Some(channel_id) = channel_id {
            for user in team {
                if let Err(why) = guild.move_member(&context, user.id, channel_id).await {
                    println!("Cannot move user: {:?}", why);
                }
            }
        }
    }
}

async fn start_server(context: &Context<'_>) -> Result<()> {
    let draft = context.data().draft.lock().await.clone();
    let team_names = context.data().team_names.lock().await.clone();
    let config = &context.data().config;

    let Some(dathost_config) = config.dathost_config() else {
        let summary = format_setup_summary(
            &draft,
            &team_names,
            config.local_server_url(),
            config.post_setup_msg.as_deref(),
        );
        context.send(|m| m.content(summary)).await?;
        move_teams_to_channels(context, config, &draft).await;
        reset_draft(context).await?;
        clear_queue(context).await?;
        return Ok(());
    };

    println!("Launching server...");
    let response = MessageBuilder::new().push("Starting server...").build();
    let msg = context.send(|m| m.content(response)).await?;
    let steam_ids = context.data().steam_id_cache.lock().await.clone();
    let team_a_players: Vec<Player> = draft
        .team_a
        .iter()
        .map(|u| steam_ids.get(u.id.as_u64()).unwrap().to_string())
        .map(|s| u64::from(SteamId::parse(s).unwrap()))
        .map(|s| Player {
            steam_id_64: s.to_string(),
            team: match draft.team_b_start_side == "t" {
                true => Team::Team1.to_string(),
                false => Team::Team2.to_string(),
            },
        })
        .collect();
    let team_b_players: Vec<Player> = draft
        .team_b
        .iter()
        .map(|u| steam_ids.get(u.id.as_u64()).unwrap().to_string())
        .map(|s| u64::from(SteamId::parse(s).unwrap()))
        .map(|s| Player {
            steam_id_64: s.to_string(),
            team: match draft.team_b_start_side == "ct" {
                true => Team::Team1.to_string(),
                false => Team::Team2.to_string(),
            },
        })
        .collect();
    let players: Vec<Player> = team_a_players.into_iter().chain(team_b_players).collect();

    let server_id = &dathost_config.server_id;
    let match_end_url = dathost_config.match_end_url.clone();
    let authorization_header = match config.scrimbot_api_config.clone() {
        None => "".to_string(),
        Some(c) => format!("TOKEN {}", c.scrimbot_api_token),
    };

    let (team1_name, team2_name) = resolve_starting_sides(&draft, &team_names);
    let body = &StartMatch {
        game_server_id: server_id.clone(),
        team1: MatchTeam { name: team1_name },
        team2: MatchTeam { name: team2_name },
        players,
        settings: MatchSettings {
            map: draft.selected_map.clone(),
            connect_time: 60 * 10,
            match_begin_countdown: 20,
            password: "".to_string(),
        },
        webhooks: MatchWebhooks {
            match_end_url,
            authorization_header,
        },
    };
    println!("Starting server with the following params:");
    println!(
        "{}",
        serde_json::to_string(&body).unwrap_or("cannot deserialize body".to_string())
    );
    let client = DathostClient::new(dathost_config).await?;
    let resp = client.start_match(body).await?;
    println!("Start match response code - {}", &resp.status());

    if !resp.status().is_success() {
        msg.edit(context.clone(), |m| {
            m.content(&format!(
                "Server failed to start, match POST response code: {}",
                &resp.status().as_str()
            ))
        })
        .await?;
        return Ok(());
    }
    let server = client.get_server(&dathost_config.server_id).await?;
    let host_name = match server.custom_domain {
        Some(s) => {
            if s.is_empty() {
                server.ip
            } else {
                s
            }
        }
        None => server.ip,
    };
    let game_url = format!("{}:{}", host_name, server.ports.game);
    let gotv_url = format!("{}:{}", host_name, server.ports.gotv);
    // this can later be added back once steam links work again
    // let game_link = format!("steam://connect/{}", &game_url);
    // let gotv_link = format!("steam://connect/{}", &gotv_url);
    // let client = Client::new();
    // let t_url = client
    //     .get("https://tinyurl.com/api-create.php")
    //     .query(&[("url", &game_link)])
    //     .send()
    //     .await?
    //     .text()
    //     .await?;
    // let t_gotv_url = client
    //     .get("https://tinyurl.com/api-create.php")
    //     .query(&[("url", &gotv_link)])
    //     .send()
    //     .await?
    //     .text()
    //     .await?;
    let eos = format_setup_summary(
        &draft,
        &team_names,
        Some(game_url.as_str()),
        config.post_setup_msg.as_deref(),
    );
    msg.edit(context.clone(), |m| {
        m.content(eos)
            .components(|c| c.add_action_row(create_server_conn_button_row(true)))
    })
    .await?;

    let draft = context.data().draft.lock().await.clone();
    move_teams_to_channels(context, config, &draft).await;

    reset_draft(context).await?;
    clear_queue(context).await?;

    let mut cib = msg
        .clone()
        .into_message()
        .await?
        .await_component_interactions(context)
        .timeout(Duration::from_secs(60 * 5))
        .build();
    loop {
        let opt = cib.next().await;
        match opt {
            Some(mci) => {
                mci.create_interaction_response(context, |r| {
                    r.kind(InteractionResponseType::ChannelMessageWithSource)
                        .interaction_response_data(|d| {
                            d.ephemeral(true)
                                .content(format!("GOTV: ||`connect {}`||", &gotv_url))
                        })
                })
                .await?;
            }
            None => {
                // remove console cmds interaction on timeout
                msg.into_message()
                    .await?
                    .edit(context, |m| {
                        m.components(|c| c.add_action_row(create_server_conn_button_row(false)))
                    })
                    .await?;
                break;
            }
        }
    }
    Ok(())
}

pub fn create_server_conn_button_row(show_cmds: bool) -> CreateActionRow {
    let mut ar = CreateActionRow::default();
    if show_cmds {
        let mut console_button = CreateButton::default();
        console_button.custom_id("console");
        console_button.label("GOTV");
        console_button.style(ButtonStyle::Secondary);
        console_button.emoji(ReactionType::Unicode("📺".parse().unwrap()));
        ar.add_button(console_button);
    }
    ar
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::model::id::UserId;

    fn make_user(id: u64, name: &str) -> User {
        let mut user = User::default();
        user.id = UserId(id);
        user.name = name.to_string();
        user
    }

    fn make_draft(side_b_pick: &str) -> Draft {
        let cap_a = make_user(1, "alice");
        let cap_b = make_user(2, "bob");
        Draft {
            captain_a: Some(cap_a.clone()),
            captain_b: Some(cap_b.clone()),
            team_a: vec![cap_a, make_user(3, "carol")],
            team_b: vec![cap_b, make_user(4, "dave")],
            team_b_start_side: side_b_pick.to_string(),
            current_picker: None,
            map_votes: HashMap::new(),
            selected_map: "de_mirage".to_string(),
        }
    }

    #[test]
    fn resolve_starting_sides_handles_both_picks_and_custom_names() {
        let draft_b_t = make_draft("t");
        let team_names = HashMap::new();
        assert_eq!(
            resolve_starting_sides(&draft_b_t, &team_names),
            ("Team alice".to_string(), "Team bob".to_string())
        );

        let draft_b_ct = make_draft("ct");
        let mut custom_names = HashMap::new();
        custom_names.insert(1, "Alpha".to_string());
        custom_names.insert(2, "Bravo".to_string());
        assert_eq!(
            resolve_starting_sides(&draft_b_ct, &custom_names),
            ("Bravo".to_string(), "Alpha".to_string())
        );
    }

    #[test]
    fn format_setup_summary_includes_teams_map_sides_connect_and_post_msg() {
        let draft = make_draft("ct");
        let mut custom_names = HashMap::new();
        custom_names.insert(1, "Alpha".to_string());
        let summary = format_setup_summary(
            &draft,
            &custom_names,
            Some("192.168.1.10:27015"),
            Some("GLHF!"),
        );

        assert!(summary.contains("**Team Alpha:**"));
        assert!(summary.contains("- @alice"));
        assert!(summary.contains("**Team bob:**"));
        assert!(summary.contains("- @dave"));
        assert!(summary.contains("Map: `de_mirage`"));
        assert!(summary.contains("**Starting Sides:** Team bob (CT) vs Alpha (T)"));
        assert!(summary.contains("**Connect:** ||`connect 192.168.1.10:27015`||"));
        assert!(summary.contains("GLHF!"));

        let without_optional = format_setup_summary(&draft, &custom_names, Some("   "), Some("   "));
        assert!(!without_optional.contains("**Connect:**"));
        assert!(!without_optional.contains("GLHF!"));
    }
}
