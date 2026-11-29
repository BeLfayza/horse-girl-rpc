use crate::TrainingStats;
use crate::hachimi::{self, HachimiApi, Il2CppGetFieldValueFn};
use std::ffi::{CStr, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_DISPLAY_STRING_UTF16_LENGTH: i32 = 512;

// SceneDefine.SceneId.SingleMode — the scene a career run lives in.
const SINGLE_MODE_SCENE_ID: i32 = 8;

const READ_STATUS_UNKNOWN: u8 = 0;
const READ_STATUS_UNAVAILABLE: u8 = 1;
const READ_STATUS_AVAILABLE: u8 = 2;
const READ_STATUS_ERROR: u8 = 3;

static ICON_TELEMETRY_ERROR_REPORTED: AtomicBool = AtomicBool::new(false);
static PLAYER_NAME_ERROR_REPORTED: AtomicBool = AtomicBool::new(false);
static PLAYER_NAME: Mutex<Option<String>> = Mutex::new(None);
static LAST_PROBE_VIEW_ID: AtomicI32 = AtomicI32::new(i32::MIN);
static LAST_STORY_PROBE: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

type Il2CppRuntimeInvokeFn = unsafe extern "C" fn(
    method: *const c_void,
    object: *mut c_void,
    params: *mut *mut c_void,
    exception: *mut *mut c_void,
) -> *mut c_void;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CharacterIconIdentity {
    pub character_id: i32,
    pub current_card_id: i32,
    pub selected_card_id: i32,
    pub base_card_id: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainingTelemetry {
    pub character_name: String,
    pub scenario_name: String,
    pub stats: TrainingStats,
    pub icon: Option<CharacterIconIdentity>,
    // Career energy (WorkSingleModeCharaData HP). Max can exceed 100 via support
    // cards, career events, and scenario items, so it is never assumed to be 100.
    pub energy: Option<u32>,
    pub max_energy: Option<u32>,
    // Motivation, 1..=5. Mapped to AWFUL/BAD/NORMAL/GOOD/GREAT for display.
    pub mood: Option<u32>,
    // Set while the player is on a scenario shop screen. The Training activity
    // stays (character, scenario, icon, Energy) but the stats line is replaced
    // by this label until they leave the screen.
    pub shop_state: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GameSnapshot {
    Training(TrainingTelemetry),
    // Non-career screen. `title` is always "Umamusume"; `details` names the
    // screen ("In Home Screen", "Scouting...", "Reading Story", ...). The state
    // field carries finer location (Home tab, scout type, story chapter, event
    // name) when the game exposes it; otherwise it is empty.
    MainMenu {
        title: &'static str,
        details: &'static str,
        state: Option<String>,
    },
    Unavailable,
}

impl TrainingTelemetry {
    pub fn discord_activity_name(&self) -> String {
        format!("Training {}", self.character_name)
    }

    // Large-image hover text. Replaces the character name with the Energy/Mood
    // status line; falls back to the name when neither reading is available.
    pub fn discord_large_text(&self) -> String {
        let mut status = String::new();
        if let (Some(energy), Some(max_energy)) = (self.energy, self.max_energy) {
            status.push_str(&format!("Energy {energy}/{max_energy}"));
        }
        if let Some(mood) = self.mood.and_then(mood_name) {
            if !status.is_empty() {
                status.push_str(" | ");
            }
            status.push_str("Mood ");
            status.push_str(mood);
        }
        if status.is_empty() {
            self.character_name.clone()
        } else {
            status
        }
    }

    pub fn discord_details(&self) -> String {
        let scenario_name = self
            .scenario_name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if scenario_name.to_ascii_lowercase().ends_with("scenario") {
            scenario_name
        } else {
            format!("{scenario_name} Scenario")
        }
    }

    // State line: the shop label while on a shop screen, otherwise live stats.
    pub fn discord_state(&self) -> String {
        match self.shop_state {
            Some(shop) => shop.to_owned(),
            None => self.stats.to_discord_state(),
        }
    }
}

struct TelemetryRuntime {
    runtime_invoke: Il2CppRuntimeInvokeFn,
    work_data_manager_class: usize,
    master_data_manager_class: usize,
    get_single_mode: usize,
    get_is_exist_playing_data: usize,
    get_scenario_id: usize,
    get_character: usize,
    get_chara_id: usize,
    get_speed: usize,
    get_stamina: usize,
    get_power: usize,
    get_guts: usize,
    get_wiz: usize,
    get_chara_name: usize,
    get_hp: usize,
    get_max_hp: usize,
    get_motivation: usize,
    get_master_single_mode_scenario: usize,
    get_scenario: usize,
    get_scenario_name: usize,
    screen: Option<ScreenRuntime>,
    icon: Option<IconTelemetryRuntime>,
    screen_content: Option<ScreenContentRuntime>,
    screen_extras: Option<ScreenExtrasRuntime>,
    player_name: Option<PlayerNameRuntime>,
}

// Resolves SceneManager lazily at init but tolerates absence, so a game update
// that renames the scene API only drops menu detection rather than killing
// training telemetry.
struct ScreenRuntime {
    scene_manager_class: usize,
    get_current_scene_id: usize,
    get_current_view_id: usize,
    get_current_view_controller: Option<usize>,
}

struct IconTelemetryRuntime {
    get_card_id: usize,
    get_race_dress_id: usize,
    get_card_id_from_dress_id: usize,
    master_data_manager_class: usize,
    get_master_card_data: usize,
    get_base_card: usize,
    card_data_id_field: usize,
}

// Optional screen-content lookups (story chapter, event name). Everything here
// soft-fails: if any class/field/method is missing or the field APIs are absent,
// these features drop out without aborting plugin init.
struct ScreenContentRuntime {
    // Story event name. The id comes from WorkStoryEventData; GetEventName is a
    // static on Gallop.StoryEventUtil and is the game's own title resolver, so
    // no master-data instance is needed.
    work_data_manager_class: usize,
    get_story_event_data: usize,
    get_story_event_id: usize,
    get_event_name: usize,
    // MasterDataManager singleton, needed for the character-story name lookup.
    master_data_manager_class: usize,
    // Event-story playback title (TempData -> StoryEventData -> current episode).
    temp_data_class: usize,
    story_event_temp_data_field: usize,
    current_story_event_story_field: usize,
    get_story_event_story_title: usize,
    // Main-story chapter/episode (field reads; requires optional field APIs).
    episode_data_field: usize,
    is_in_main_story_field: usize,
    episode_main_story_field: usize,
    main_story_part_id_field: usize,
    main_story_episode_index_field: usize,
    // Character-story: id -> chara name + episode.
    episode_is_chara_story_field: usize,
    episode_chara_story_id_field: usize,
    get_master_chara_story_data: usize,
    get_chara_story: usize,
    chara_story_chara_id_field: usize,
    chara_story_episode_index_field: usize,
    get_master_chara_data: usize,
    get_chara: usize,
    get_chara_name: usize,
    // Optional story titles: a missing getter only drops the title suffix.
    main_story_title_getter: Option<usize>,
    main_story_story_id_field: Option<usize>,
    get_story_title_text: Option<usize>,
    chara_story_title_getter: Option<usize>,
    // Optional extra/event playback details (series name + episode number).
    story_event_id_field: Option<usize>,
    story_event_episode_index_field: Option<usize>,
    story_extra_temp_data_field: Option<usize>,
    current_extra_story_data_field: Option<usize>,
    story_extra_id_field: Option<usize>,
    story_extra_episode_index_field: Option<usize>,
    get_story_extra_story_title: Option<usize>,
    wowk_extra_model_field: Option<usize>,
    get_story_model_title: Option<usize>,
    get_extra_story_data: Option<usize>,
    get_extra_model: Option<usize>,
    // Extra Story category/screen from SceneManager -> EpisodeExtraViewController._model.
    episode_extra_model_field: Option<usize>,
    get_extra_category: Option<usize>,
    get_extra_screen_type: Option<usize>,
    // StoryManager.StoryId is the story currently playing; 0 while idle. It is
    // what separates a real playback from the sticky TempData story pointers.
    story_manager_class: Option<usize>,
    get_story_id: Option<usize>,
    // Raw Id/StoryId1 of the extra/event master rows, used by the diagnostic
    // probe only.
    story_extra_record_id_field: Option<usize>,
    story_extra_story_id1_field: Option<usize>,
    story_event_record_id_field: Option<usize>,
    story_event_story_id1_field: Option<usize>,
}

// Per-screen Discord state enrichment. Resolution is fail-soft: a missing
// class/field disables this whole optional group but never aborts init. Story
// playback state lives in ScreenContentRuntime, which resolves independently.
struct ScreenExtrasRuntime {
    // StoryEvent: point total (WorkStoryEventData.get_EventPt()).
    get_story_event_data: usize,
    get_event_pt: usize,
    // Champions Meeting: league + current-round W-L.
    get_champions_data: usize,
    get_champions_league: usize,
    get_champions_current_round: usize,
    get_champions_win_num: usize,
    get_champions_lose_num: usize,
    // Team Stadium: best point, live rank, promotion line.
    get_team_stadium_data: usize,
    get_team_stadium_info: usize,
    get_team_stadium_user: usize,
    get_team_stadium_ranking: usize,
    get_team_stadium_border_line: usize,
    team_stadium_user_best_point_field: usize,
    team_stadium_ranking_rank_field: usize,
    team_stadium_border_promotion_point_field: usize,
    // Gallery: the character card being viewed.
    get_gallery_data: usize,
    get_gallery_character: usize,
    get_gallery_chara_id: usize,
    get_gallery_card_id: usize,
    // Circle: name.
    get_circle_data: usize,
    get_circle_name: usize,
}

// Player/trainer name. WorkDataManager.UserData.UserName is an ObscuredString,
// so the value must be decrypted before it can be read.
struct PlayerNameRuntime {
    get_user_data: usize,
    get_user_name: usize,
    obscured_get_decrypted: usize,
}

impl PlayerNameRuntime {
    fn resolve(
        api: &HachimiApi,
        image: *const c_void,
        work_data_manager_class: usize,
    ) -> Result<Self, String> {
        let work_user_data_class = require_class(api, image, c"Gallop", c"WorkUserData")?;

        // ObscuredString is defined in Plugins.dll, not umamusume.dll, so the
        // class must be resolved from that assembly's image. Fall back to the
        // main image if the assembly lookup fails.
        let plugins_image = unsafe { (api.il2cpp_get_assembly_image)(c"Plugins.dll".as_ptr()) };
        let obscured_image = if plugins_image.is_null() {
            image
        } else {
            plugins_image
        };
        let obscured_string_class = require_class(
            api,
            obscured_image,
            c"CodeStage.AntiCheat.ObscuredTypes",
            c"ObscuredString",
        )?;

        Ok(Self {
            get_user_data: require_method(
                api,
                work_data_manager_class,
                c"get_UserData",
                0,
                "Gallop.WorkDataManager.get_UserData",
            )?,
            get_user_name: require_method(
                api,
                work_user_data_class,
                c"get_UserName",
                0,
                "Gallop.WorkUserData.get_UserName",
            )?,
            obscured_get_decrypted: require_method(
                api,
                obscured_string_class,
                c"GetDecrypted",
                0,
                "CodeStage.AntiCheat.ObscuredTypes.ObscuredString.GetDecrypted",
            )
            .or_else(|_| {
                require_method(
                    api,
                    obscured_string_class,
                    c"ToString",
                    0,
                    "CodeStage.AntiCheat.ObscuredTypes.ObscuredString.ToString",
                )
            })?,
        })
    }

    fn read(&self, runtime: &TelemetryRuntime, api: &HachimiApi) -> Result<String, String> {
        let work_data_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(
                runtime.work_data_manager_class as *mut c_void
            )
        };
        if work_data_manager.is_null() {
            return Err("WorkDataManager singleton is unavailable".to_owned());
        }

        let user_data = runtime.invoke_object(
            self.get_user_data,
            work_data_manager,
            &mut [],
            "WorkDataManager.get_UserData",
        )?;
        if user_data.is_null() {
            return Err("WorkDataManager.get_UserData returned null".to_owned());
        }

        let obscured_name = runtime.invoke_object(
            self.get_user_name,
            user_data,
            &mut [],
            "WorkUserData.get_UserName",
        )?;
        if obscured_name.is_null() {
            return Err("WorkUserData.get_UserName returned null".to_owned());
        }

        let name_object = runtime.invoke_object(
            self.obscured_get_decrypted,
            obscured_name,
            &mut [],
            "ObscuredString.GetDecrypted",
        )?;
        if name_object.is_null() {
            return Err("ObscuredString.GetDecrypted returned null".to_owned());
        }

        let name = il2cpp_string_to_rust(api, name_object, "player name")?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err("player name is empty".to_owned());
        }
        Ok(name)
    }
}

impl TelemetryRuntime {
    fn resolve(api: &HachimiApi) -> Result<Self, String> {
        let runtime_invoke_pointer =
            unsafe { (api.il2cpp_resolve_symbol)(c"il2cpp_runtime_invoke".as_ptr()) };
        if runtime_invoke_pointer.is_null() {
            return Err("IL2CPP export is unavailable: il2cpp_runtime_invoke".to_owned());
        }

        let image = unsafe { (api.il2cpp_get_assembly_image)(c"umamusume.dll".as_ptr()) };
        if image.is_null() {
            return Err("IL2CPP assembly is unavailable: umamusume.dll".to_owned());
        }

        let work_data_manager_class = require_class(api, image, c"Gallop", c"WorkDataManager")?;
        let master_data_manager_class = require_class(api, image, c"Gallop", c"MasterDataManager")?;
        let work_single_mode_data_class =
            require_class(api, image, c"Gallop", c"WorkSingleModeData")?;
        let work_single_mode_chara_data_class =
            require_class(api, image, c"Gallop", c"WorkSingleModeCharaData")?;
        let master_data_util_class = require_class(api, image, c"Gallop", c"MasterDataUtil")?;
        let master_single_mode_scenario_class =
            require_class(api, image, c"Gallop", c"MasterSingleModeScenario")?;
        let single_mode_scenario_class = require_nested_class(
            api,
            master_single_mode_scenario_class,
            c"SingleModeScenario",
            "Gallop.MasterSingleModeScenario.SingleModeScenario",
        )?;
        let icon = match IconTelemetryRuntime::resolve(
            api,
            image,
            work_single_mode_chara_data_class,
            master_data_manager_class,
        ) {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                hachimi::log_warn(format!(
                    "Character icon telemetry is unavailable; text RPC remains active: {error}"
                ));
                None
            }
        };
        let screen = match ScreenRuntime::resolve(api, image) {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                hachimi::log_warn(format!(
                    "Main menu detection is unavailable; training RPC remains active: {error}"
                ));
                None
            }
        };

        Ok(Self {
            // Hachimi resolves IL2CPP exports from the loaded GameAssembly module.
            runtime_invoke: unsafe {
                std::mem::transmute::<*mut c_void, Il2CppRuntimeInvokeFn>(runtime_invoke_pointer)
            },
            work_data_manager_class,
            master_data_manager_class,
            get_single_mode: require_method(
                api,
                work_data_manager_class,
                c"get_SingleMode",
                0,
                "Gallop.WorkDataManager.get_SingleMode",
            )?,
            get_is_exist_playing_data: require_method(
                api,
                work_single_mode_data_class,
                c"get_IsExistPlayingData",
                0,
                "Gallop.WorkSingleModeData.get_IsExistPlayingData",
            )?,
            get_scenario_id: require_method(
                api,
                work_single_mode_data_class,
                c"GetScenarioId",
                0,
                "Gallop.WorkSingleModeData.GetScenarioId",
            )?,
            get_character: require_method(
                api,
                work_single_mode_data_class,
                c"get_Character",
                0,
                "Gallop.WorkSingleModeData.get_Character",
            )?,
            get_chara_id: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_CharaId",
                0,
                "Gallop.WorkSingleModeCharaData.get_CharaId",
            )?,
            get_speed: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Speed",
                0,
                "Gallop.WorkSingleModeCharaData.get_Speed",
            )?,
            get_stamina: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Stamina",
                0,
                "Gallop.WorkSingleModeCharaData.get_Stamina",
            )?,
            get_power: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Power",
                0,
                "Gallop.WorkSingleModeCharaData.get_Power",
            )?,
            get_guts: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Guts",
                0,
                "Gallop.WorkSingleModeCharaData.get_Guts",
            )?,
            get_wiz: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Wiz",
                0,
                "Gallop.WorkSingleModeCharaData.get_Wiz",
            )?,
            get_chara_name: require_method(
                api,
                master_data_util_class,
                c"GetCharaNameByCharaId",
                1,
                "Gallop.MasterDataUtil.GetCharaNameByCharaId",
            )?,
            get_hp: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Hp",
                0,
                "Gallop.WorkSingleModeCharaData.get_Hp",
            )?,
            get_max_hp: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_MaxHp",
                0,
                "Gallop.WorkSingleModeCharaData.get_MaxHp",
            )?,
            get_motivation: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_Motivation",
                0,
                "Gallop.WorkSingleModeCharaData.get_Motivation",
            )?,
            get_master_single_mode_scenario: require_method(
                api,
                master_data_manager_class,
                c"get_masterSingleModeScenario",
                0,
                "Gallop.MasterDataManager.get_masterSingleModeScenario",
            )?,
            get_scenario: require_method(
                api,
                master_single_mode_scenario_class,
                c"Get",
                1,
                "Gallop.MasterSingleModeScenario.Get",
            )?,
            get_scenario_name: require_method(
                api,
                single_mode_scenario_class,
                c"GetName",
                1,
                "Gallop.MasterSingleModeScenario.SingleModeScenario.GetName",
            )?,
            icon,
            screen,
            // Story chapter and event name are optional: resolving them must
            // never abort plugin init.
            screen_content: match ScreenContentRuntime::resolve(
                api,
                image,
                work_data_manager_class,
                master_data_manager_class,
            ) {
                Some(content) => Some(content),
                None => {
                    hachimi::log_warn(
                        "Story/event name detection is unavailable; menu RPC stays active",
                    );
                    None
                }
            },
            // Per-screen state enrichment is optional: each screen's group
            // resolves independently and must never abort plugin init.
            screen_extras: match ScreenExtrasRuntime::resolve(
                api,
                image,
                work_data_manager_class,
            ) {
                Some(extras) => Some(extras),
                None => {
                    hachimi::log_warn(
                        "Per-screen state detection is unavailable; menu RPC stays active",
                    );
                    None
                }
            },
            // Player name is optional: a missing chain only drops the name from
            // the RPC, never the rest of the activity.
            player_name: match PlayerNameRuntime::resolve(api, image, work_data_manager_class) {
                Ok(runtime) => Some(runtime),
                Err(error) => {
                    hachimi::log_warn(format!(
                        "Player name detection is unavailable; RPC omits the name: {error}"
                    ));
                    None
                }
            },
        })
    }

    fn read(&self, api: &HachimiApi) -> Result<GameSnapshot, String> {
        // Read scene/view first. IsExistPlayingData is a saved flag that stays
        // true after leaving a career, so screen state decides whether training
        // stats are shown at all.
        let (scene_id, view_id) = match self.screen.as_ref() {
            Some(screen) => (
                screen.current_scene_id(self, api),
                screen.current_view_id(self, api),
            ),
            None => (None, None),
        };

        // TODO(diagnostic): one line per ViewId change, so the shop screens can
        // be identified from the Hachimi log. Remove once they are confirmed.
        if let Some(id) = view_id {
            if LAST_PROBE_VIEW_ID.swap(id, Ordering::Relaxed) != id {
                hachimi::log_info(format!(
                    "ScreenState probe: view_id={id} scene={scene_id:?} extras={}",
                    RUNTIME.get().map(|r| r.screen_extras.is_some()).unwrap_or(false)
                ));
            }
        }

        // Career runs live in the SingleMode scene. Gameplay views show live
        // stats; the scenario shop views keep the same Training activity but
        // swap the stats line for what the player is doing there.
        let in_career = scene_id == Some(SINGLE_MODE_SCENE_ID)
            && matches!(view_id, Some(id) if (1100..=1400).contains(&id) || is_shop_view(id));

        if !in_career {
            self.refresh_player_name(api);
            return Ok(describe_screen(view_id, api));
        }

        let work_data_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(self.work_data_manager_class as *mut c_void)
        };
        if work_data_manager.is_null() {
            return Ok(GameSnapshot::Unavailable);
        }

        let single_mode = self.invoke_object(
            self.get_single_mode,
            work_data_manager,
            &mut [],
            "WorkDataManager.get_SingleMode",
        )?;
        if single_mode.is_null() {
            return Ok(GameSnapshot::Unavailable);
        }

        if !self.invoke_bool(
            api,
            self.get_is_exist_playing_data,
            single_mode,
            "WorkSingleModeData.get_IsExistPlayingData",
        )? {
            return Ok(GameSnapshot::Unavailable);
        }

        let scenario_id = self.invoke_i32(
            api,
            self.get_scenario_id,
            single_mode,
            "WorkSingleModeData.GetScenarioId",
        )?;
        if scenario_id <= 0 {
            return Ok(GameSnapshot::Unavailable);
        }
        let scenario_name = self.invoke_scenario_name(api, scenario_id)?;
        if scenario_name.trim().is_empty() {
            return Ok(GameSnapshot::Unavailable);
        }

        let character = self.invoke_object(
            self.get_character,
            single_mode,
            &mut [],
            "WorkSingleModeData.get_Character",
        )?;
        if character.is_null() {
            return Ok(GameSnapshot::Unavailable);
        }

        let chara_id = self.invoke_i32(
            api,
            self.get_chara_id,
            character,
            "WorkSingleModeCharaData.get_CharaId",
        )?;
        if chara_id <= 0 {
            return Ok(GameSnapshot::Unavailable);
        }

        let character_name = self.invoke_character_name(api, chara_id)?;
        if character_name.trim().is_empty() {
            return Ok(GameSnapshot::Unavailable);
        }

        let mood = self
            .invoke_stat(
                api,
                self.get_motivation,
                character,
                "WorkSingleModeCharaData.get_Motivation",
            )
            .ok()
            .filter(|motivation| (1..=5).contains(motivation));

        let energy = self.invoke_stat(
            api,
            self.get_hp,
            character,
            "WorkSingleModeCharaData.get_Hp",
        );
        let max_energy = self.invoke_stat(
            api,
            self.get_max_hp,
            character,
            "WorkSingleModeCharaData.get_MaxHp",
        );
        // A missing or invalid reading is not fatal; the Energy display is simply
        // omitted rather than dropping the whole Training activity.
        let (energy, max_energy) = match (energy, max_energy) {
            (Ok(energy), Ok(max_energy)) if energy > 0 && max_energy > 0 => {
                (Some(energy), Some(max_energy))
            }
            _ => (None, None),
        };

        let icon = self.icon.as_ref().and_then(|runtime| {
            match runtime.read(self, api, character, chara_id) {
                Ok(identity) => {
                    ICON_TELEMETRY_ERROR_REPORTED.store(false, Ordering::Release);
                    Some(identity)
                }
                Err(error) => {
                    if !ICON_TELEMETRY_ERROR_REPORTED.swap(true, Ordering::AcqRel) {
                        hachimi::log_warn(format!(
                            "Character icon detection failed; text RPC remains active: {error}"
                        ));
                    }
                    None
                }
            }
        });

        let stats = TrainingStats {
            speed: self.invoke_stat(
                api,
                self.get_speed,
                character,
                "WorkSingleModeCharaData.get_Speed",
            )?,
            stamina: self.invoke_stat(
                api,
                self.get_stamina,
                character,
                "WorkSingleModeCharaData.get_Stamina",
            )?,
            power: self.invoke_stat(
                api,
                self.get_power,
                character,
                "WorkSingleModeCharaData.get_Power",
            )?,
            guts: self.invoke_stat(
                api,
                self.get_guts,
                character,
                "WorkSingleModeCharaData.get_Guts",
            )?,
            // The game names its intelligence stat "Wiz"; Discord displays it as WIT.
            wit: self.invoke_stat(
                api,
                self.get_wiz,
                character,
                "WorkSingleModeCharaData.get_Wiz",
            )?,
        };

        Ok(GameSnapshot::Training(TrainingTelemetry {
            character_name: character_name.trim().to_owned(),
            scenario_name: scenario_name.trim().to_owned(),
            stats,
            icon,
            energy,
            max_energy,
            mood,
            shop_state: shop_state(view_id),
        }))
    }

    // Caches the decrypted trainer name for the RPC worker. Failures keep the
    // last good value, so a transient read error never blanks the name.
    fn refresh_player_name(&self, api: &HachimiApi) {
        let runtime = match self.player_name.as_ref() {
            Some(runtime) => runtime,
            None => return,
        };

        match runtime.read(self, api) {
            Ok(name) => {
                PLAYER_NAME_ERROR_REPORTED.store(false, Ordering::Release);
                match PLAYER_NAME.lock() {
                    Ok(mut cached) => *cached = Some(name),
                    Err(poisoned) => *poisoned.into_inner() = Some(name),
                }
            }
            Err(error) => {
                if !PLAYER_NAME_ERROR_REPORTED.swap(true, Ordering::AcqRel) {
                    hachimi::log_warn(format!(
                        "Player name is unavailable; RPC omits the name: {error}"
                    ));
                }
            }
        }
    }

    fn invoke(
        &self,
        method: usize,
        object: *mut c_void,
        params: &mut [*mut c_void],
        operation: &'static str,
    ) -> Result<*mut c_void, String> {
        let mut exception = ptr::null_mut();
        let params_pointer = if params.is_empty() {
            ptr::null_mut()
        } else {
            params.as_mut_ptr()
        };

        let result = unsafe {
            (self.runtime_invoke)(
                method as *const c_void,
                object,
                params_pointer,
                &mut exception,
            )
        };

        if exception.is_null() {
            Ok(result)
        } else {
            Err(format!("managed exception in {operation}"))
        }
    }

    fn invoke_object(
        &self,
        method: usize,
        object: *mut c_void,
        params: &mut [*mut c_void],
        operation: &'static str,
    ) -> Result<*mut c_void, String> {
        self.invoke(method, object, params, operation)
    }

    fn invoke_i32(
        &self,
        api: &HachimiApi,
        method: usize,
        object: *mut c_void,
        operation: &'static str,
    ) -> Result<i32, String> {
        self.invoke_i32_with_params(api, method, object, &mut [], operation)
    }

    fn invoke_i32_with_params(
        &self,
        api: &HachimiApi,
        method: usize,
        object: *mut c_void,
        params: &mut [*mut c_void],
        operation: &'static str,
    ) -> Result<i32, String> {
        let boxed = self.invoke(method, object, params, operation)?;
        if boxed.is_null() {
            return Err(format!("{operation} returned no value"));
        }

        let value = unsafe { (api.il2cpp_unbox)(boxed) };
        if value.is_null() {
            return Err(format!("{operation} returned an invalid boxed value"));
        }

        Ok(unsafe { ptr::read_unaligned(value.cast::<i32>()) })
    }

    fn invoke_bool(
        &self,
        api: &HachimiApi,
        method: usize,
        object: *mut c_void,
        operation: &'static str,
    ) -> Result<bool, String> {
        let boxed = self.invoke(method, object, &mut [], operation)?;
        if boxed.is_null() {
            return Err(format!("{operation} returned no value"));
        }

        let value = unsafe { (api.il2cpp_unbox)(boxed) };
        if value.is_null() {
            return Err(format!("{operation} returned an invalid boxed value"));
        }

        Ok(unsafe { ptr::read_unaligned(value.cast::<u8>()) } != 0)
    }

    fn invoke_stat(
        &self,
        api: &HachimiApi,
        method: usize,
        character: *mut c_void,
        operation: &'static str,
    ) -> Result<u32, String> {
        let value = self.invoke_i32(api, method, character, operation)?;
        u32::try_from(value).map_err(|_| format!("{operation} returned a negative value"))
    }

    fn invoke_character_name(&self, api: &HachimiApi, chara_id: i32) -> Result<String, String> {
        let mut chara_id_argument = chara_id;
        let mut params = [(&mut chara_id_argument as *mut i32).cast::<c_void>()];
        let string = self.invoke(
            self.get_chara_name,
            ptr::null_mut(),
            &mut params,
            "MasterDataUtil.GetCharaNameByCharaId",
        )?;
        if string.is_null() {
            return Err(format!(
                "MasterDataUtil.GetCharaNameByCharaId returned null for character {chara_id}"
            ));
        }

        il2cpp_string_to_rust(api, string, "character name")
    }

    fn invoke_scenario_name(&self, api: &HachimiApi, scenario_id: i32) -> Result<String, String> {
        let master_data_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(self.master_data_manager_class as *mut c_void)
        };
        if master_data_manager.is_null() {
            return Err("MasterDataManager singleton is unavailable".to_owned());
        }

        let master_scenarios = self.invoke_object(
            self.get_master_single_mode_scenario,
            master_data_manager,
            &mut [],
            "MasterDataManager.get_masterSingleModeScenario",
        )?;
        if master_scenarios.is_null() {
            return Err("masterSingleModeScenario is unavailable".to_owned());
        }

        let mut scenario_id_argument = scenario_id;
        let mut scenario_params = [(&mut scenario_id_argument as *mut i32).cast::<c_void>()];
        let scenario = self.invoke_object(
            self.get_scenario,
            master_scenarios,
            &mut scenario_params,
            "MasterSingleModeScenario.Get",
        )?;
        if scenario.is_null() {
            return Err(format!(
                "MasterSingleModeScenario.Get returned null for scenario {scenario_id}"
            ));
        }

        // GetName(true) deletes line breaks without inserting a space. Keep the original
        // whitespace here; discord_details() safely collapses it to single spaces.
        let mut remove_new_line = 0_u8;
        let mut name_params = [(&mut remove_new_line as *mut u8).cast::<c_void>()];
        let string = self.invoke(
            self.get_scenario_name,
            scenario,
            &mut name_params,
            "MasterSingleModeScenario.SingleModeScenario.GetName",
        )?;
        if string.is_null() {
            return Err(format!(
                "SingleModeScenario.GetName returned null for scenario {scenario_id}"
            ));
        }

        il2cpp_string_to_rust(api, string, "scenario name")
    }
}

impl IconTelemetryRuntime {
    fn resolve(
        api: &HachimiApi,
        image: *const c_void,
        work_single_mode_chara_data_class: usize,
        master_data_manager_class: usize,
    ) -> Result<Self, String> {
        let gallop_util_class = require_class(api, image, c"Gallop", c"GallopUtil")?;
        let master_card_data_class = require_class(api, image, c"Gallop", c"MasterCardData")?;
        let card_data_class = require_nested_class(
            api,
            master_card_data_class,
            c"CardData",
            "Gallop.MasterCardData.CardData",
        )?;

        Ok(Self {
            get_card_id: require_method(
                api,
                work_single_mode_chara_data_class,
                c"get_CardId",
                0,
                "Gallop.WorkSingleModeCharaData.get_CardId",
            )?,
            get_race_dress_id: require_method(
                api,
                work_single_mode_chara_data_class,
                c"GetRaceDressId",
                1,
                "Gallop.WorkSingleModeCharaData.GetRaceDressId",
            )?,
            get_card_id_from_dress_id: require_method(
                api,
                gallop_util_class,
                c"GetCardIdFromDressId",
                2,
                "Gallop.GallopUtil.GetCardIdFromDressId",
            )?,
            master_data_manager_class,
            get_master_card_data: require_method(
                api,
                master_data_manager_class,
                c"get_masterCardData",
                0,
                "Gallop.MasterDataManager.get_masterCardData",
            )?,
            get_base_card: require_method(
                api,
                master_card_data_class,
                c"GetCommonRareCardDataByCharaId",
                1,
                "Gallop.MasterCardData.GetCommonRareCardDataByCharaId",
            )?,
            card_data_id_field: require_field(
                api,
                card_data_class,
                c"Id",
                "Gallop.MasterCardData.CardData.Id",
            )?,
        })
    }

    fn read(
        &self,
        telemetry: &TelemetryRuntime,
        api: &HachimiApi,
        character: *mut c_void,
        character_id: i32,
    ) -> Result<CharacterIconIdentity, String> {
        let selected_card_id = telemetry.invoke_i32(
            api,
            self.get_card_id,
            character,
            "WorkSingleModeCharaData.get_CardId",
        )?;
        if selected_card_id <= 0 {
            return Err("active character has no valid card ID".to_owned());
        }

        let current_card_id = self
            .current_costume_card_id(telemetry, api, character, character_id)
            .filter(|card_id| *card_id > 0)
            .unwrap_or(selected_card_id);
        let base_card_id = self
            .base_card_id(telemetry, api, character_id)
            .filter(|card_id| *card_id > 0)
            .unwrap_or(selected_card_id);

        Ok(CharacterIconIdentity {
            character_id,
            current_card_id,
            selected_card_id,
            base_card_id,
        })
    }

    fn current_costume_card_id(
        &self,
        telemetry: &TelemetryRuntime,
        api: &HachimiApi,
        character: *mut c_void,
        character_id: i32,
    ) -> Option<i32> {
        let mut apply_dress_change = 1_u8;
        let mut dress_params = [(&mut apply_dress_change as *mut u8).cast::<c_void>()];
        let dress_id = telemetry
            .invoke_i32_with_params(
                api,
                self.get_race_dress_id,
                character,
                &mut dress_params,
                "WorkSingleModeCharaData.GetRaceDressId",
            )
            .ok()?;
        if dress_id <= 0 {
            return None;
        }

        let mut character_id_argument = character_id;
        let mut dress_id_argument = dress_id;
        let mut params = [
            (&mut character_id_argument as *mut i32).cast::<c_void>(),
            (&mut dress_id_argument as *mut i32).cast::<c_void>(),
        ];
        telemetry
            .invoke_i32_with_params(
                api,
                self.get_card_id_from_dress_id,
                ptr::null_mut(),
                &mut params,
                "GallopUtil.GetCardIdFromDressId",
            )
            .ok()
    }

    fn base_card_id(
        &self,
        telemetry: &TelemetryRuntime,
        api: &HachimiApi,
        character_id: i32,
    ) -> Option<i32> {
        let master_data_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(self.master_data_manager_class as *mut c_void)
        };
        if master_data_manager.is_null() {
            return None;
        }

        let master_card_data = telemetry
            .invoke_object(
                self.get_master_card_data,
                master_data_manager,
                &mut [],
                "MasterDataManager.get_masterCardData",
            )
            .ok()?;
        if master_card_data.is_null() {
            return None;
        }

        let mut character_id_argument = character_id;
        let mut params = [(&mut character_id_argument as *mut i32).cast::<c_void>()];
        let card_data = telemetry
            .invoke_object(
                self.get_base_card,
                master_card_data,
                &mut params,
                "MasterCardData.GetCommonRareCardDataByCharaId",
            )
            .ok()?;
        if card_data.is_null() {
            return None;
        }

        let mut card_id = 0_i32;
        let get_field_value = api.il2cpp_get_field_value?;
        unsafe {
            get_field_value(
                card_data,
                self.card_data_id_field as *mut c_void,
                (&mut card_id as *mut i32).cast::<c_void>(),
            );
        }
        Some(card_id)
    }
}

impl ScreenRuntime {
    fn resolve(api: &HachimiApi, image: *const c_void) -> Result<Self, String> {
        // SceneManager lives in the Gallop namespace.
        let scene_manager_class = require_class(api, image, c"Gallop", c"SceneManager")?;
        let get_current_view_id = require_method(
            api,
            scene_manager_class,
            c"GetCurrentViewId",
            0,
            "SceneManager.GetCurrentViewId",
        )?;
        let get_current_scene_id = require_method(
            api,
            scene_manager_class,
            c"GetCurrentSceneId",
            0,
            "SceneManager.GetCurrentSceneId",
        )?;
        let get_current_view_controller = require_method(
            api,
            scene_manager_class,
            c"GetCurrentViewController",
            0,
            "SceneManager.GetCurrentViewController",
        )
        .ok();

        Ok(Self {
            scene_manager_class,
            get_current_scene_id,
            get_current_view_id,
            get_current_view_controller,
        })
    }

    fn current_view_controller(
        &self,
        telemetry: &TelemetryRuntime,
        api: &HachimiApi,
    ) -> Option<*mut c_void> {
        let get_current_view_controller = self.get_current_view_controller?;
        let scene_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(self.scene_manager_class as *mut c_void)
        };
        if scene_manager.is_null() {
            return None;
        }

        telemetry
            .invoke_object(
                get_current_view_controller,
                scene_manager,
                &mut [],
                "SceneManager.GetCurrentViewController",
            )
            .ok()
    }

    // None = not a recognized screen. Some(view_id) = recognized, caller decides
    // how to describe it.
    fn current_view_id(&self, telemetry: &TelemetryRuntime, api: &HachimiApi) -> Option<i32> {
        let scene_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(self.scene_manager_class as *mut c_void)
        };
        if scene_manager.is_null() {
            return None;
        }

        telemetry
            .invoke_i32(
                api,
                self.get_current_view_id,
                scene_manager,
                "SceneManager.GetCurrentViewId",
            )
            .ok()
    }

    fn current_scene_id(&self, telemetry: &TelemetryRuntime, api: &HachimiApi) -> Option<i32> {
        let scene_manager = unsafe {
            (api.il2cpp_get_singleton_like_instance)(self.scene_manager_class as *mut c_void)
        };
        if scene_manager.is_null() {
            return None;
        }

        telemetry
            .invoke_i32(
                api,
                self.get_current_scene_id,
                scene_manager,
                "SceneManager.GetCurrentSceneId",
            )
            .ok()
    }
}

// Motivation is 1..=5; anything else is treated as missing.
fn mood_name(motivation: u32) -> Option<&'static str> {
    let name = match motivation {
        1 => "AWFUL",
        2 => "BAD",
        3 => "NORMAL",
        4 => "GOOD",
        5 => "GREAT",
        _ => return None,
    };
    Some(name)
}

// Scenario shop ViewIds. Trackblazer's item shop and Grand Concert's song
// screen sit outside the gameplay view range, so they are handled explicitly.
fn is_shop_view(view_id: i32) -> bool {
    matches!(view_id, 1610 | 1620)
}

fn shop_state(view_id: Option<i32>) -> Option<&'static str> {
    match view_id {
        Some(1610) => Some("Buying Items"),
        Some(1620) => Some("Learning Songs"),
        _ => None,
    }
}

// Maps a ViewId to a Discord-facing screen description. Anything not listed is
// treated as unavailable so detail pages and popups never leak. Title is always
// "Umamusume"; the details string names the screen.
pub(crate) fn screen_details(view_id: i32) -> Option<&'static str> {
    let details = match view_id {
        100 | 101 => "In Home Screen",
        1400 => "Enhancing...",
        3000 | 3400 | 3410 => "Reading Story",
        400 | 401 => "In Race Screen",
        300 => "Scouting...",
        200 => "Watching Live",
        5710 => "In Live Theater",
        5800 | 5810 => "In Club",
        4000..=4090 => "In Team Trials",
        5600 | 5610 | 5650 => "In Daily Race",
        5620 | 5630 => "In Legend Race",
        5900..=5902 => "In Champions Meeting",
        5730 => "In Shop",
        5400 => "Viewing Missions",
        8100 | 8101 => "In Events Screen",
        8500 => "In Map Event",
        5510 | 5530 | 5540 => "Browsing Support Cards",
        5225 | 5226 => "In Character Gallery",
        6000 | 7010..=7013 => "Playing Crane Game",
        6100..=6109 => "In Room Match",
        6200..=6207 => "In Practice Race",
        6300..=6303 => "In Training Challenge",
        6450..=6456 => "In Jobs",
        8250..=8263 => "In Team Building",
        8270..=8295 => "In Heroes",
        8310 | 8311 => "In Collect Event",
        8320..=8322 => "In Collect Raid",
        8350..=8352 => "In Factor Research",
        8360 | 8361 => "In Ultimate Race",
        8400 | 8401 => "In Campaign",
        8150..=8160 => "In Challenge Match",
        _ => return None,
    };
    Some(details)
}

impl ScreenContentRuntime {
    // Returns None when any piece is missing so the caller keeps working without
    // story/event detail. The first failing step is logged so a game update that
    // renames a class/field surfaces in the Hachimi log instead of failing silent.
    fn resolve(
        api: &HachimiApi,
        image: *const c_void,
        work_data_manager_class: usize,
        master_data_manager_class: usize,
    ) -> Option<Self> {
        let failure = |step: &str| -> Option<Self> {
            hachimi::log_warn(format!(
                "Story/event name lookup is unavailable at '{step}'; continuing without it"
            ));
            None
        };

        let work_story_event_data_class = match require_class(api, image, c"Gallop", c"WorkStoryEventData") {
            Ok(class) => class,
            Err(_) => return failure("class WorkStoryEventData"),
        };
        let story_event_util_class = match require_class(api, image, c"Gallop", c"StoryEventUtil") {
            Ok(class) => class,
            Err(_) => return failure("class StoryEventUtil"),
        };
        let temp_data_class = match require_class(api, image, c"Gallop", c"TempData") {
            Ok(class) => class,
            Err(_) => return failure("class TempData"),
        };
        let episode_temp_data_class = match require_nested_class(
            api,
            temp_data_class,
            c"EpisodeTempData",
            "Gallop.TempData.EpisodeTempData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class TempData.EpisodeTempData"),
        };
        let story_event_temp_data_class = match require_nested_class(
            api,
            temp_data_class,
            c"StoryEventTempData",
            "Gallop.TempData.StoryEventTempData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class TempData.StoryEventTempData"),
        };
        let master_story_event_story_data_class = match require_class(
            api,
            image,
            c"Gallop",
            c"MasterStoryEventStoryData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("class MasterStoryEventStoryData"),
        };
        let master_story_event_story_row_class = match require_nested_class(
            api,
            master_story_event_story_data_class,
            c"StoryEventStoryData",
            "Gallop.MasterStoryEventStoryData.StoryEventStoryData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class MasterStoryEventStoryData.StoryEventStoryData"),
        };
        let master_main_story_data_class = match require_class(api, image, c"Gallop", c"MasterMainStoryData") {
            Ok(class) => class,
            Err(_) => return failure("class MasterMainStoryData"),
        };
        let master_chara_story_data_class = match require_class(
            api,
            image,
            c"Gallop",
            c"MasterCharaStoryData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("class MasterCharaStoryData"),
        };
        let main_story_data_class = match require_nested_class(
            api,
            master_main_story_data_class,
            c"MainStoryData",
            "MasterMainStoryData.MainStoryData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class MasterMainStoryData.MainStoryData"),
        };
        let chara_story_data_class = match require_nested_class(
            api,
            master_chara_story_data_class,
            c"CharaStoryData",
            "MasterCharaStoryData.CharaStoryData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class MasterCharaStoryData.CharaStoryData"),
        };
        let master_chara_data_class = match require_class(api, image, c"Gallop", c"MasterCharaData") {
            Ok(class) => class,
            Err(_) => return failure("class MasterCharaData"),
        };
        let chara_data_class = match require_nested_class(
            api,
            master_chara_data_class,
            c"CharaData",
            "MasterCharaData.CharaData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class MasterCharaData.CharaData"),
        };

        // Optional title/extra-story lookups. Each is resolved independently:
        // a renamed class or field only drops that suffix, never story detection.
        let story_util_class = require_class(api, image, c"Gallop", c"StoryUtil").ok();
        let story_extra_temp_data_class = require_nested_class(
            api,
            temp_data_class,
            c"StoryExtraTempData",
            "Gallop.TempData.StoryExtraTempData",
        )
        .ok();
        let master_story_extra_story_data_class =
            require_class(api, image, c"Gallop", c"MasterStoryExtraStoryData").ok();
        let story_extra_story_row_class = master_story_extra_story_data_class.and_then(|class| {
            require_nested_class(
                api,
                class,
                c"StoryExtraStoryData",
                "Gallop.MasterStoryExtraStoryData.StoryExtraStoryData",
            )
            .ok()
        });
        let work_extra_story_data_class =
            require_class(api, image, c"Gallop", c"WorkExtraStoryData").ok();
        let story_model_base_class = work_extra_story_data_class.and_then(|class| {
            require_nested_class(
                api,
                class,
                c"StoryModelBase",
                "Gallop.WorkExtraStoryData.StoryModelBase",
            )
            .ok()
        });
        let episode_extra_controller_class =
            require_class(api, image, c"Gallop", c"EpisodeExtraViewController").ok();
        let episode_extra_model_class =
            require_class(api, image, c"Gallop", c"EpisodeExtraModel").ok();
        let story_manager_class = require_class(api, image, c"Gallop", c"StoryManager").ok();

        // Field lookups use the optional field APIs; bail out if absent.
        if api.il2cpp_get_field_from_name.is_none() {
            return failure("IL2CPP export il2cpp_get_field_from_name");
        }
        if api.il2cpp_get_field_value.is_none() {
            return failure("IL2CPP export il2cpp_get_field_value");
        }

        Some(Self {
            work_data_manager_class,
            master_data_manager_class,
            get_story_event_data: require_method(
                api,
                work_data_manager_class,
                c"get_StoryEventData",
                0,
                "Gallop.WorkDataManager.get_StoryEventData",
            )
            .ok()?,
            get_story_event_id: require_method(
                api,
                work_story_event_data_class,
                c"get_StoryEventId",
                0,
                "Gallop.WorkStoryEventData.get_StoryEventId",
            )
            .ok()?,
            // Static: invoked with a null object; arg count 1 (the event id).
            get_event_name: require_method(
                api,
                story_event_util_class,
                c"GetEventName",
                1,
                "Gallop.StoryEventUtil.GetEventName",
            )
            .ok()?,
            temp_data_class,
            story_event_temp_data_field: require_field(
                api,
                temp_data_class,
                c"StoryEventData",
                "Gallop.TempData.StoryEventData",
            )
            .ok()?,
            current_story_event_story_field: require_field(
                api,
                story_event_temp_data_class,
                c"CurrentMasterStoryEventStoryData",
                "Gallop.TempData.StoryEventTempData.CurrentMasterStoryEventStoryData",
            )
            .ok()?,
            get_story_event_story_title: require_method(
                api,
                master_story_event_story_row_class,
                c"get_Title",
                0,
                "Gallop.MasterStoryEventStoryData.StoryEventStoryData.get_Title",
            )
            .ok()?,
            episode_data_field: require_field(
                api,
                temp_data_class,
                c"EpisodeData",
                "Gallop.TempData.EpisodeData",
            )
            .ok()?,
            is_in_main_story_field: require_field(
                api,
                temp_data_class,
                c"IsInMainStory",
                "Gallop.TempData.IsInMainStory",
            )
            .ok()?,
            episode_main_story_field: require_field(
                api,
                episode_temp_data_class,
                c"CurrentMainStoryData",
                "Gallop.TempData.EpisodeTempData.CurrentMainStoryData",
            )
            .ok()?,
            main_story_part_id_field: require_field(
                api,
                main_story_data_class,
                c"PartId",
                "MasterMainStoryData.MainStoryData.PartId",
            )
            .ok()?,
            main_story_episode_index_field: match require_field(
                api,
                main_story_data_class,
                c"EpisodeIndex",
                "MasterMainStoryData.MainStoryData.EpisodeIndex",
            ) {
                Ok(field) => field,
                Err(_) => return failure("field MainStoryData.EpisodeIndex"),
            },
            episode_is_chara_story_field: match require_field(
                api,
                episode_temp_data_class,
                c"IsPlayCharacterStory",
                "Gallop.TempData.EpisodeTempData.IsPlayCharacterStory",
            ) {
                Ok(field) => field,
                Err(_) => return failure("field EpisodeTempData.IsPlayCharacterStory"),
            },
            episode_chara_story_id_field: match require_field(
                api,
                episode_temp_data_class,
                c"CurrentCharacterStoryID",
                "Gallop.TempData.EpisodeTempData.CurrentCharacterStoryID",
            ) {
                Ok(field) => field,
                Err(_) => return failure("field EpisodeTempData.CurrentCharacterStoryID"),
            },
            get_master_chara_story_data: match require_method(
                api,
                master_data_manager_class,
                c"get_masterCharaStoryData",
                0,
                "Gallop.MasterDataManager.get_masterCharaStoryData",
            ) {
                Ok(method) => method,
                Err(_) => return failure("method get_masterCharaStoryData"),
            },
            get_chara_story: match require_method(
                api,
                master_chara_story_data_class,
                c"Get",
                1,
                "Gallop.MasterCharaStoryData.Get",
            ) {
                Ok(method) => method,
                Err(_) => return failure("method MasterCharaStoryData.Get"),
            },
            chara_story_chara_id_field: match require_field(
                api,
                chara_story_data_class,
                c"CharaId",
                "MasterCharaStoryData.CharaStoryData.CharaId",
            ) {
                Ok(field) => field,
                Err(_) => return failure("field CharaStoryData.CharaId"),
            },
            chara_story_episode_index_field: match require_field(
                api,
                chara_story_data_class,
                c"EpisodeIndex",
                "MasterCharaStoryData.CharaStoryData.EpisodeIndex",
            ) {
                Ok(field) => field,
                Err(_) => return failure("field CharaStoryData.EpisodeIndex"),
            },
            get_master_chara_data: match require_method(
                api,
                master_data_manager_class,
                c"get_masterCharaData",
                0,
                "Gallop.MasterDataManager.get_masterCharaData",
            ) {
                Ok(method) => method,
                Err(_) => return failure("method get_masterCharaData"),
            },
            get_chara: match require_method(
                api,
                master_chara_data_class,
                c"Get",
                1,
                "Gallop.MasterCharaData.Get",
            ) {
                Ok(method) => method,
                Err(_) => return failure("method MasterCharaData.Get"),
            },
            get_chara_name: match require_method(
                api,
                chara_data_class,
                c"get_Name",
                0,
                "Gallop.MasterCharaData.CharaData.get_Name",
            ) {
                Ok(method) => method,
                Err(_) => return failure("method CharaData.get_Name"),
            },
            // Optional title fields. None simply means no suffix.
            main_story_title_getter: require_method(
                api,
                main_story_data_class,
                c"get_StoryNumberTitle",
                0,
                "Gallop.MasterMainStoryData.MainStoryData.get_StoryNumberTitle",
            )
            .ok(),
            main_story_story_id_field: require_field(
                api,
                main_story_data_class,
                c"StoryId1",
                "Gallop.MasterMainStoryData.MainStoryData.StoryId1",
            )
            .ok(),
            get_story_title_text: story_util_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"GetStoryTitleText",
                    1,
                    "Gallop.StoryUtil.GetStoryTitleText",
                )
                .ok()
            }),
            chara_story_title_getter: require_method(
                api,
                chara_story_data_class,
                c"get_Title",
                0,
                "Gallop.MasterCharaStoryData.CharaStoryData.get_Title",
            )
            .ok(),
            story_event_id_field: require_field(
                api,
                master_story_event_story_row_class,
                c"StoryEventId",
                "Gallop.MasterStoryEventStoryData.StoryEventStoryData.StoryEventId",
            )
            .ok(),
            story_event_episode_index_field: require_field(
                api,
                master_story_event_story_row_class,
                c"EpisodeIndexId",
                "Gallop.MasterStoryEventStoryData.StoryEventStoryData.EpisodeIndexId",
            )
            .ok(),
            story_extra_temp_data_field: require_field(
                api,
                temp_data_class,
                c"StoryExtraData",
                "Gallop.TempData.StoryExtraData",
            )
            .ok(),
            current_extra_story_data_field: story_extra_temp_data_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"CurrentMasterStoryData",
                    "Gallop.TempData.StoryExtraTempData.CurrentMasterStoryData",
                )
                .ok()
            }),
            story_extra_id_field: story_extra_story_row_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"StoryExtraId",
                    "Gallop.MasterStoryExtraStoryData.StoryExtraStoryData.StoryExtraId",
                )
                .ok()
            }),
            story_extra_episode_index_field: story_extra_story_row_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"EpisodeIndexId",
                    "Gallop.MasterStoryExtraStoryData.StoryExtraStoryData.EpisodeIndexId",
                )
                .ok()
            }),
            get_story_extra_story_title: story_extra_story_row_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"get_Title",
                    0,
                    "Gallop.MasterStoryExtraStoryData.StoryExtraStoryData.get_Title",
                )
                .ok()
            }),
            wowk_extra_model_field: story_extra_temp_data_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"WowkExtraModel",
                    "Gallop.TempData.StoryExtraTempData.WowkExtraModel",
                )
                .ok()
            }),
            get_story_model_title: story_model_base_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"GetStoryTitle",
                    1,
                    "Gallop.WorkExtraStoryData.StoryModelBase.GetStoryTitle",
                )
                .ok()
            }),
            get_extra_story_data: require_method(
                api,
                work_data_manager_class,
                c"get_ExtraStoryData",
                0,
                "Gallop.WorkDataManager.get_ExtraStoryData",
            )
            .ok(),
            get_extra_model: work_extra_story_data_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"get_ExtraModel",
                    0,
                    "Gallop.WorkExtraStoryData.get_ExtraModel",
                )
                .ok()
            }),
            episode_extra_model_field: episode_extra_controller_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"_model",
                    "Gallop.EpisodeExtraViewController._model",
                )
                .ok()
            }),
            get_extra_category: episode_extra_model_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"get_CurrentCategory",
                    0,
                    "Gallop.EpisodeExtraModel.get_CurrentCategory",
                )
                .ok()
            }),
            get_extra_screen_type: episode_extra_model_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"get_CurrentScreenType",
                    0,
                    "Gallop.EpisodeExtraModel.get_CurrentScreenType",
                )
                .ok()
            }),
            story_manager_class,
            get_story_id: story_manager_class.and_then(|class| {
                require_method(
                    api,
                    class,
                    c"get_StoryId",
                    0,
                    "Gallop.StoryManager.get_StoryId",
                )
                .ok()
            }),
            story_extra_record_id_field: story_extra_story_row_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"Id",
                    "Gallop.MasterStoryExtraStoryData.StoryExtraStoryData.Id",
                )
                .ok()
            }),
            story_extra_story_id1_field: story_extra_story_row_class.and_then(|class| {
                require_field(
                    api,
                    class,
                    c"StoryId1",
                    "Gallop.MasterStoryExtraStoryData.StoryExtraStoryData.StoryId1",
                )
                .ok()
            }),
            story_event_record_id_field: require_field(
                api,
                master_story_event_story_row_class,
                c"Id",
                "Gallop.MasterStoryEventStoryData.StoryEventStoryData.Id",
            )
            .ok(),
            story_event_story_id1_field: require_field(
                api,
                master_story_event_story_row_class,
                c"StoryId1",
                "Gallop.MasterStoryEventStoryData.StoryEventStoryData.StoryId1",
            )
            .ok(),
        })
    }
}

impl ScreenExtrasRuntime {
    // Returns None when any required lookup is missing; this only disables the
    // optional extras group, never the core RPC or story detection.
    fn resolve(
        api: &HachimiApi,
        image: *const c_void,
        work_data_manager_class: usize,
    ) -> Option<Self> {
        let failure = |step: &str| -> Option<Self> {
            hachimi::log_warn(format!(
                "Per-screen state lookup is unavailable at '{step}'; continuing without it"
            ));
            None
        };

        // StoryEvent points.
        let get_story_event_data = match require_method(
            api,
            work_data_manager_class,
            c"get_StoryEventData",
            0,
            "Gallop.WorkDataManager.get_StoryEventData",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method get_StoryEventData"),
        };
        let work_story_event_data_class = match require_class(api, image, c"Gallop", c"WorkStoryEventData") {
            Ok(class) => class,
            Err(_) => return failure("class WorkStoryEventData"),
        };
        let get_event_pt = match require_method(
            api,
            work_story_event_data_class,
            c"get_EventPt",
            0,
            "Gallop.WorkStoryEventData.get_EventPt",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkStoryEventData.get_EventPt"),
        };

        // Champions Meeting.
        let get_champions_data = match require_method(
            api,
            work_data_manager_class,
            c"get_ChampionsData",
            0,
            "Gallop.WorkDataManager.get_ChampionsData",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method get_ChampionsData"),
        };
        let champions_data_class = match require_class(api, image, c"Gallop", c"WorkChampionsData") {
            Ok(class) => class,
            Err(_) => return failure("class WorkChampionsData"),
        };
        let get_champions_league = match require_method(
            api,
            champions_data_class,
            c"get_League",
            0,
            "Gallop.WorkChampionsData.get_League",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkChampionsData.get_League"),
        };
        let get_champions_current_round = match require_method(
            api,
            champions_data_class,
            c"get_CurrentRoundData",
            0,
            "Gallop.WorkChampionsData.get_CurrentRoundData",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkChampionsData.get_CurrentRoundData"),
        };
        let champions_round_data_class = match require_nested_class(
            api,
            champions_data_class,
            c"ChampionsRoundData",
            "Gallop.WorkChampionsData.ChampionsRoundData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class WorkChampionsData.ChampionsRoundData"),
        };
        let get_champions_win_num = match require_method(
            api,
            champions_round_data_class,
            c"get_WinNum",
            0,
            "Gallop.WorkChampionsData.ChampionsRoundData.get_WinNum",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method ChampionsRoundData.get_WinNum"),
        };
        let get_champions_lose_num = match require_method(
            api,
            champions_round_data_class,
            c"get_LoseNum",
            0,
            "Gallop.WorkChampionsData.ChampionsRoundData.get_LoseNum",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method ChampionsRoundData.get_LoseNum"),
        };

        // Team Stadium. The rank/border data live on nested classes of the
        // top-level TeamStadium* types.
        let get_team_stadium_data = match require_method(
            api,
            work_data_manager_class,
            c"get_TeamStadiumData",
            0,
            "Gallop.WorkDataManager.get_TeamStadiumData",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method get_TeamStadiumData"),
        };
        let work_team_stadium_data_class =
            match require_class(api, image, c"Gallop", c"WorkTeamStadiumData") {
                Ok(class) => class,
                Err(_) => return failure("class WorkTeamStadiumData"),
            };
        let get_team_stadium_info = match require_method(
            api,
            work_team_stadium_data_class,
            c"get_TeamStadiumInfo",
            0,
            "Gallop.WorkTeamStadiumData.get_TeamStadiumInfo",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkTeamStadiumData.get_TeamStadiumInfo"),
        };
        let team_stadium_info_class = match require_class(api, image, c"Gallop", c"TeamStadiumInfo") {
            Ok(class) => class,
            Err(_) => return failure("class TeamStadiumInfo"),
        };
        let get_team_stadium_user = match require_method(
            api,
            team_stadium_info_class,
            c"get_TeamStadiumUser",
            0,
            "Gallop.TeamStadiumInfo.get_TeamStadiumUser",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method TeamStadiumInfo.get_TeamStadiumUser"),
        };
        let team_stadium_user_class = match require_class(api, image, c"Gallop", c"TeamStadiumUser") {
            Ok(class) => class,
            Err(_) => return failure("class TeamStadiumUser"),
        };
        let team_stadium_user_best_point_field = match require_field(
            api,
            team_stadium_user_class,
            c"best_point",
            "TeamStadiumUser.best_point",
        ) {
            Ok(field) => field,
            Err(_) => return failure("field TeamStadiumUser.best_point"),
        };
        let get_team_stadium_ranking = match require_method(
            api,
            team_stadium_info_class,
            c"get_Ranking",
            0,
            "Gallop.TeamStadiumInfo.get_Ranking",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method TeamStadiumInfo.get_Ranking"),
        };
        let team_stadium_ranking_class = match require_nested_class(
            api,
            team_stadium_info_class,
            c"TeamStadiumRanking",
            "Gallop.TeamStadiumInfo.TeamStadiumRanking",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class TeamStadiumInfo.TeamStadiumRanking"),
        };
        let team_stadium_ranking_rank_field = match require_field(
            api,
            team_stadium_ranking_class,
            c"rank",
            "TeamStadiumRanking.rank",
        ) {
            Ok(field) => field,
            Err(_) => return failure("field TeamStadiumRanking.rank"),
        };
        let get_team_stadium_border_line = match require_method(
            api,
            team_stadium_info_class,
            c"get_BorderLine",
            0,
            "Gallop.TeamStadiumInfo.get_BorderLine",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method TeamStadiumInfo.get_BorderLine"),
        };
        let team_stadium_border_line_class = match require_nested_class(
            api,
            team_stadium_info_class,
            c"TeamStadiumBorderLine",
            "Gallop.TeamStadiumInfo.TeamStadiumBorderLine",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class TeamStadiumInfo.TeamStadiumBorderLine"),
        };
        let team_stadium_border_promotion_point_field = match require_field(
            api,
            team_stadium_border_line_class,
            c"promotion_point",
            "TeamStadiumBorderLine.promotion_point",
        ) {
            Ok(field) => field,
            Err(_) => return failure("field TeamStadiumBorderLine.promotion_point"),
        };

        // Gallery: the character card being viewed.
        let get_gallery_data = match require_method(
            api,
            work_data_manager_class,
            c"get_GalleryData",
            0,
            "Gallop.WorkDataManager.get_GalleryData",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method get_GalleryData"),
        };
        let gallery_data_class = match require_class(api, image, c"Gallop", c"WorkGalleryData") {
            Ok(class) => class,
            Err(_) => return failure("class WorkGalleryData"),
        };
        let get_gallery_character = match require_method(
            api,
            gallery_data_class,
            c"get_Character",
            0,
            "Gallop.WorkGalleryData.get_Character",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkGalleryData.get_Character"),
        };
        let gallery_chara_data_class = match require_nested_class(
            api,
            gallery_data_class,
            c"WorkGalleryModeCharaData",
            "Gallop.WorkGalleryData.WorkGalleryModeCharaData",
        ) {
            Ok(class) => class,
            Err(_) => return failure("nested class WorkGalleryData.WorkGalleryModeCharaData"),
        };
        let get_gallery_chara_id = match require_method(
            api,
            gallery_chara_data_class,
            c"get_CharaId",
            0,
            "Gallop.WorkGalleryData.WorkGalleryModeCharaData.get_CharaId",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkGalleryModeCharaData.get_CharaId"),
        };
        let get_gallery_card_id = match require_method(
            api,
            gallery_chara_data_class,
            c"get_CardId",
            0,
            "Gallop.WorkGalleryData.WorkGalleryModeCharaData.get_CardId",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkGalleryModeCharaData.get_CardId"),
        };

        // Circle name.
        let get_circle_data = match require_method(
            api,
            work_data_manager_class,
            c"get_CircleData",
            0,
            "Gallop.WorkDataManager.get_CircleData",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method get_CircleData"),
        };
        let circle_data_class = match require_class(api, image, c"Gallop", c"WorkCircleData") {
            Ok(class) => class,
            Err(_) => return failure("class WorkCircleData"),
        };
        let get_circle_name = match require_method(
            api,
            circle_data_class,
            c"get_CircleName",
            0,
            "Gallop.WorkCircleData.get_CircleName",
        ) {
            Ok(method) => method,
            Err(_) => return failure("method WorkCircleData.get_CircleName"),
        };

        Some(Self {
            get_story_event_data,
            get_event_pt,
            get_champions_data,
            get_champions_league,
            get_champions_current_round,
            get_champions_win_num,
            get_champions_lose_num,
            get_team_stadium_data,
            get_team_stadium_info,
            get_team_stadium_user,
            get_team_stadium_ranking,
            get_team_stadium_border_line,
            team_stadium_user_best_point_field,
            team_stadium_ranking_rank_field,
            team_stadium_border_promotion_point_field,
            get_gallery_data,
            get_gallery_character,
            get_gallery_chara_id,
            get_gallery_card_id,
            get_circle_data,
            get_circle_name,
        })
    }
}

// Appends a story title to the base label, keeping the base when no title is
// available so the RPC never loses the episode line.
fn with_story_title(base: String, title: Option<String>) -> String {
    match title {
        Some(title) => format!("{base} | {title}"),
        None => base,
    }
}

// Builds "{Series} Episode {n} | {Title}" from optional parts.
fn compose_story_state(
    series: Option<String>,
    episode: Option<i32>,
    title: Option<String>,
) -> Option<String> {
    let series = series
        .map(|series| series.trim().to_owned())
        .filter(|series| !series.is_empty());
    let episode = episode.filter(|episode| *episode > 0);
    let title = title
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty());

    let mut base = String::new();
    if let Some(series) = &series {
        base.push_str(series);
    }
    if let Some(episode) = episode {
        if !base.is_empty() {
            base.push(' ');
        }
        base.push_str(&format!("Episode {episode}"));
    }

    match (base.is_empty(), title) {
        (false, Some(title)) => Some(format!("{base} | {title}")),
        (false, None) => Some(base),
        (true, Some(title)) => Some(title),
        (true, None) => None,
    }
}

fn read_invoked_string(
    runtime: &TelemetryRuntime,
    api: &HachimiApi,
    method: usize,
    object: *mut c_void,
    operation: &'static str,
) -> Option<String> {
    let string_object = runtime
        .invoke_object(method, object, &mut [], operation)
        .ok()?;
    if string_object.is_null() {
        return None;
    }

    let value = il2cpp_string_to_rust(api, string_object, operation).ok()?;
    let value = value.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn main_story_title(
    runtime: &TelemetryRuntime,
    content: &ScreenContentRuntime,
    api: &HachimiApi,
    main_story: *mut c_void,
    story_id: i32,
) -> Option<String> {
    // Prefer the row's own title accessor.
    if let Some(getter) = content.main_story_title_getter {
        if let Some(title) = read_invoked_string(
            runtime,
            api,
            getter,
            main_story,
            "MasterMainStoryData.MainStoryData.get_StoryNumberTitle",
        ) {
            return Some(title);
        }
    }

    // Fallback: the game's generic story-title resolver for the first story id.
    if let (Some(getter), true) = (content.get_story_title_text, story_id > 0) {
        let mut id_argument = story_id;
        let mut params = [(&mut id_argument as *mut i32).cast::<c_void>()];
        if let Ok(title_object) = runtime.invoke(
            getter,
            ptr::null_mut(),
            &mut params,
            "StoryUtil.GetStoryTitleText",
        ) {
            if !title_object.is_null() {
                if let Ok(title) = il2cpp_string_to_rust(api, title_object, "main story title") {
                    let title = title.trim().to_owned();
                    if !title.is_empty() {
                        return Some(title);
                    }
                }
            }
        }
    }

    None
}

// Reads the currently-playing Main Story from TempData (a Singleton, so
// reachable): "Chapter {PartId} Episode {EpisodeIndex} | {Title}". Character
// stories resolve their own "{CharaName} Episode {n} | {Title}". Returns None
// when no main/character story is playing or a link in the chain is missing.
fn fetch_story_state(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;
    let get_field_value = api.il2cpp_get_field_value?;

    let temp_data = unsafe {
        (api.il2cpp_get_singleton_like_instance)(content.temp_data_class as *mut c_void)
    };
    if temp_data.is_null() {
        return None;
    }

    let mut in_main_story = false;
    unsafe {
        get_field_value(
            temp_data,
            content.is_in_main_story_field as *mut c_void,
            (&mut in_main_story as *mut bool).cast::<c_void>(),
        );
    }

    let mut episode_data: *mut c_void = ptr::null_mut();
    unsafe {
        get_field_value(
            temp_data,
            content.episode_data_field as *mut c_void,
            (&mut episode_data as *mut *mut c_void).cast::<c_void>(),
        );
    }
    if episode_data.is_null() {
        return None;
    }

    // Main story: read chapter/episode off the resolved master row.
    if in_main_story {
        let mut main_story: *mut c_void = ptr::null_mut();
        unsafe {
            get_field_value(
                episode_data,
                content.episode_main_story_field as *mut c_void,
                (&mut main_story as *mut *mut c_void).cast::<c_void>(),
            );
        }
        if main_story.is_null() {
            return None;
        }

        let mut part_id = 0_i32;
        let mut episode_index = 0_i32;
        let mut story_id = 0_i32;
        unsafe {
            get_field_value(
                main_story,
                content.main_story_part_id_field as *mut c_void,
                (&mut part_id as *mut i32).cast::<c_void>(),
            );
            get_field_value(
                main_story,
                content.main_story_episode_index_field as *mut c_void,
                (&mut episode_index as *mut i32).cast::<c_void>(),
            );
            if let Some(field) = content.main_story_story_id_field {
                get_field_value(
                    main_story,
                    field as *mut c_void,
                    (&mut story_id as *mut i32).cast::<c_void>(),
                );
            }
        }
        return if part_id > 0 && episode_index > 0 {
            let base = format!("Chapter {part_id} Episode {episode_index}");
            let title = main_story_title(runtime, content, api, main_story, story_id);
            Some(with_story_title(base, title))
        } else {
            None
        };
    }

    // Character story: resolve "{CharaName} Episode {EpisodeIndex}" from the
    // story id via master data.
    let mut is_chara_story = false;
    unsafe {
        get_field_value(
            episode_data,
            content.episode_is_chara_story_field as *mut c_void,
            (&mut is_chara_story as *mut bool).cast::<c_void>(),
        );
    }
    if !is_chara_story {
        return None;
    }

    let mut chara_story_id = 0_i32;
    unsafe {
        get_field_value(
            episode_data,
            content.episode_chara_story_id_field as *mut c_void,
            (&mut chara_story_id as *mut i32).cast::<c_void>(),
        );
    }
    if chara_story_id <= 0 {
        return None;
    }

    let master_data_manager = unsafe {
        (api.il2cpp_get_singleton_like_instance)(content.master_data_manager_class as *mut c_void)
    };
    if master_data_manager.is_null() {
        return None;
    }

    let master_chara_stories = runtime.invoke_object(
        content.get_master_chara_story_data,
        master_data_manager,
        &mut [],
        "MasterDataManager.get_masterCharaStoryData",
    ).ok()?;
    if master_chara_stories.is_null() {
        return None;
    }

    let mut story_id_argument = chara_story_id;
    let mut story_params = [(&mut story_id_argument as *mut i32).cast::<c_void>()];
    let chara_story = runtime.invoke(
        content.get_chara_story,
        master_chara_stories,
        &mut story_params,
        "MasterCharaStoryData.Get",
    ).ok()?;
    if chara_story.is_null() {
        return None;
    }

    let mut chara_id = 0_i32;
    let mut episode_index = 0_i32;
    unsafe {
        get_field_value(
            chara_story,
            content.chara_story_chara_id_field as *mut c_void,
            (&mut chara_id as *mut i32).cast::<c_void>(),
        );
        get_field_value(
            chara_story,
            content.chara_story_episode_index_field as *mut c_void,
            (&mut episode_index as *mut i32).cast::<c_void>(),
        );
    }
    if chara_id <= 0 || episode_index <= 0 {
        return None;
    }

    let story_title = content.chara_story_title_getter.and_then(|getter| {
        read_invoked_string(
            runtime,
            api,
            getter,
            chara_story,
            "MasterCharaStoryData.CharaStoryData.get_Title",
        )
    });

    let master_charas = runtime.invoke_object(
        content.get_master_chara_data,
        master_data_manager,
        &mut [],
        "MasterDataManager.get_masterCharaData",
    ).ok()?;
    if master_charas.is_null() {
        return None;
    }

    let mut chara_id_argument = chara_id;
    let mut chara_params = [(&mut chara_id_argument as *mut i32).cast::<c_void>()];
    let chara = runtime.invoke(
        content.get_chara,
        master_charas,
        &mut chara_params,
        "MasterCharaData.Get",
    ).ok()?;
    if chara.is_null() {
        return None;
    }

    let name_object = runtime.invoke_object(
        content.get_chara_name,
        chara,
        &mut [],
        "MasterCharaData.CharaData.get_Name",
    ).ok()?;
    if name_object.is_null() {
        return None;
    }

    let chara_name = il2cpp_string_to_rust(api, name_object, "character story name").ok()?;
    if chara_name.trim().is_empty() {
        return None;
    }

    Some(with_story_title(
        format!("{chara_name} Episode {episode_index}"),
        story_title,
    ))
}

fn describe_screen(view_id: Option<i32>, api: &HachimiApi) -> GameSnapshot {
    const TITLE: &str = "Umamusume";

    // An active story playback outranks the underlying view: the game keeps the
    // hub ViewId while the story overlay runs, so TempData is the source of truth.
    // IsInMainStory is cleared when playback ends, so this does not leak.
    if let Some(story) = fetch_story_state(api) {
        return GameSnapshot::MainMenu {
            title: TITLE,
            details: "Reading Story",
            state: Some(story),
        };
    }

    let view_id = match view_id {
        Some(id) => id,
        None => return GameSnapshot::Unavailable,
    };

    let details = match screen_details(view_id) {
        Some(details) => details,
        None => return GameSnapshot::Unavailable,
    };

    // Finer location where the game exposes it. Home tabs and scout type are not
    // reachable from the resolved singletons, so only a few screens carry state.
    let state = screen_state(view_id, api);

    GameSnapshot::MainMenu {
        title: TITLE,
        details,
        state,
    }
}

// State line per screen, each backed by its own reachable chain. Returns None
// where the game exposes nothing usable.
fn screen_state(view_id: i32, api: &HachimiApi) -> Option<String> {
    if matches!(view_id, 3000 | 3400 | 3410 | 8100..=8102) {
        probe_story_context(api, view_id);
    }

    match view_id {
        // Prefer active story playback, then the hub's live event id, then points.
        8100 | 8101 | 8102 => story_playback_state(api)
            .or_else(|| fetch_story_event_name(api))
            .or_else(|| fetch_event_points(api)),
        5900..=5902 => fetch_champions_state(api),
        4000..=4090 => fetch_team_stadium_state(api),
        5225 => fetch_gallery_state(api),
        3000 | 3400 | 3410 => story_playback_state(api),
        5800 | 5810 => fetch_circle_name(api),
        _ => None,
    }
}

fn fetch_story_event_name(api: &HachimiApi) -> Option<String> {
    // WorkDataManager.get_StoryEventData().get_StoryEventId() ->
    // StoryEventUtil.GetEventName(id) (the game's own title resolver).
    const OP: &str = "StoryEvent name";
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;

    let work_data_manager = unsafe {
        (api.il2cpp_get_singleton_like_instance)(content.work_data_manager_class as *mut c_void)
    };
    if work_data_manager.is_null() {
        return None;
    }

    let story_event_data = runtime
        .invoke_object(
            content.get_story_event_data,
            work_data_manager,
            &mut [],
            "WorkDataManager.get_StoryEventData",
        )
        .ok()?;
    if story_event_data.is_null() {
        return None;
    }

    let story_event_id = runtime
        .invoke_i32(
            api,
            content.get_story_event_id,
            story_event_data,
            "WorkStoryEventData.get_StoryEventId",
        )
        .ok()?;
    if story_event_id <= 0 {
        return None;
    }

    // StoryEventUtil.GetEventName(id) is static, so it is invoked with a null
    // object and the id as the sole argument.
    let mut id_argument = story_event_id;
    let mut params = [(&mut id_argument as *mut i32).cast::<c_void>()];
    let name_object = runtime
        .invoke(
            content.get_event_name,
            ptr::null_mut(),
            &mut params,
            "StoryEventUtil.GetEventName",
        )
        .ok()?;
    if name_object.is_null() {
        return None;
    }

    let name = il2cpp_string_to_rust(api, name_object, OP).ok()?;
    if name.trim().is_empty() {
        None
    } else {
        Some(name)
    }
}

fn fetch_event_points(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let extras = runtime.screen_extras.as_ref()?;

    let story_event_data = runtime.invoke_object(
        extras.get_story_event_data,
        ptr::null_mut(),
        &mut [],
        "WorkDataManager.get_StoryEventData",
    ).ok()?;
    if story_event_data.is_null() {
        return None;
    }

    let points = runtime.invoke_stat(
        api,
        extras.get_event_pt,
        story_event_data,
        "WorkStoryEventData.get_EventPt",
    ).ok()?;
    if points <= 0 {
        return None;
    }

    Some(format!("{points} event pts"))
}

fn fetch_champions_state(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let extras = runtime.screen_extras.as_ref()?;

    let champions = runtime.invoke_object(
        extras.get_champions_data,
        ptr::null_mut(),
        &mut [],
        "WorkDataManager.get_ChampionsData",
    ).ok()?;
    if champions.is_null() {
        return None;
    }

    let league_id = runtime.invoke_i32(
        api,
        extras.get_champions_league,
        champions,
        "WorkChampionsData.get_League",
    ).ok()?;
    let league = champions_league_name(league_id).unwrap_or("Champions");

    let round_data = runtime.invoke_object(
        extras.get_champions_current_round,
        champions,
        &mut [],
        "WorkChampionsData.get_CurrentRoundData",
    ).ok()?;
    if round_data.is_null() {
        return Some(league.to_owned());
    }

    let win_num = runtime.invoke_stat(
        api,
        extras.get_champions_win_num,
        round_data,
        "ChampionsRoundData.get_WinNum",
    ).ok()?;
    let lose_num = runtime.invoke_stat(
        api,
        extras.get_champions_lose_num,
        round_data,
        "ChampionsRoundData.get_LoseNum",
    ).ok()?;

    Some(format!("{league} League - {win_num}W {lose_num}L"))
}

fn fetch_team_stadium_state(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let extras = runtime.screen_extras.as_ref()?;
    let get_field_value = api.il2cpp_get_field_value?;

    let team_stadium = runtime.invoke_object(
        extras.get_team_stadium_data,
        ptr::null_mut(),
        &mut [],
        "WorkDataManager.get_TeamStadiumData",
    ).ok()?;
    if team_stadium.is_null() {
        return None;
    }

    let info = runtime.invoke_object(
        extras.get_team_stadium_info,
        team_stadium,
        &mut [],
        "WorkTeamStadiumData.get_TeamStadiumInfo",
    ).ok()?;
    if info.is_null() {
        return None;
    }

    // TeamStadiumUser.best_point, TeamStadiumRanking.rank and
    // TeamStadiumBorderLine.promotion_point are plain int fields.
    let read_int = |object: *mut c_void, field: usize| -> i32 {
        let mut value = 0_i32;
        unsafe {
            get_field_value(object, field as *mut c_void, (&mut value as *mut i32).cast::<c_void>());
        }
        value
    };

    let user = runtime.invoke_object(
        extras.get_team_stadium_user,
        info,
        &mut [],
        "TeamStadiumInfo.get_TeamStadiumUser",
    ).ok()?;
    if user.is_null() {
        return None;
    }
    let best_point = read_int(user, extras.team_stadium_user_best_point_field);

    let ranking = runtime.invoke_object(
        extras.get_team_stadium_ranking,
        info,
        &mut [],
        "TeamStadiumInfo.get_Ranking",
    ).ok()?;
    if ranking.is_null() {
        return None;
    }
    let rank = read_int(ranking, extras.team_stadium_ranking_rank_field);
    if rank <= 0 {
        return None;
    }

    let border = runtime.invoke_object(
        extras.get_team_stadium_border_line,
        info,
        &mut [],
        "TeamStadiumInfo.get_BorderLine",
    ).ok()?;
    let promotion_point = if border.is_null() {
        0
    } else {
        read_int(border, extras.team_stadium_border_promotion_point_field)
    };

    if promotion_point > 0 {
        Some(format!("Team Trials #{rank} - {best_point}/{promotion_point} pts to promote"))
    } else {
        Some(format!("Team Trials #{rank} - {best_point} pts"))
    }
}

fn fetch_gallery_state(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let extras = runtime.screen_extras.as_ref()?;

    let gallery = runtime.invoke_object(
        extras.get_gallery_data,
        ptr::null_mut(),
        &mut [],
        "WorkDataManager.get_GalleryData",
    ).ok()?;
    if gallery.is_null() {
        return None;
    }

    let chara = runtime.invoke_object(
        extras.get_gallery_character,
        gallery,
        &mut [],
        "WorkGalleryData.get_Character",
    ).ok()?;
    if chara.is_null() {
        return None;
    }

    let chara_id = runtime.invoke_stat(
        api,
        extras.get_gallery_chara_id,
        chara,
        "WorkGalleryModeCharaData.get_CharaId",
    ).ok()?;
    let card_id = runtime.invoke_stat(
        api,
        extras.get_gallery_card_id,
        chara,
        "WorkGalleryModeCharaData.get_CardId",
    ).ok()?;
    if chara_id <= 0 || card_id <= 0 {
        return None;
    }

    Some(format!("Viewing character {chara_id} card {card_id}"))
}

fn read_field_i32(
    get_field_value: Il2CppGetFieldValueFn,
    object: *mut c_void,
    field: usize,
) -> i32 {
    let mut value = 0_i32;
    unsafe {
        get_field_value(
            object,
            field as *mut c_void,
            (&mut value as *mut i32).cast::<c_void>(),
        );
    }
    value
}

// Extra Story controller state for ViewId 3400/3410: (ScreenType, category).
// ScreenType: Top = 0, Part = 1, Story = 2.
// Category: None = 0, StoryEvent = 1, Anniversary = 2.
fn extra_story_screen(api: &HachimiApi) -> Option<(i32, i32)> {
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;
    let screen = runtime.screen.as_ref()?;
    let get_field_value = api.il2cpp_get_field_value?;

    let controller = screen.current_view_controller(runtime, api)?;
    if controller.is_null() {
        return None;
    }

    let model_field = content.episode_extra_model_field?;
    let mut model: *mut c_void = ptr::null_mut();
    unsafe {
        get_field_value(
            controller,
            model_field as *mut c_void,
            (&mut model as *mut *mut c_void).cast::<c_void>(),
        );
    }
    if model.is_null() {
        return None;
    }

    let screen_type = content.get_extra_screen_type.and_then(|getter| {
        runtime
            .invoke_i32(api, getter, model, "EpisodeExtraModel.get_CurrentScreenType")
            .ok()
    })?;
    let category = content.get_extra_category.and_then(|getter| {
        runtime
            .invoke_i32(api, getter, model, "EpisodeExtraModel.get_CurrentCategory")
            .ok()
    })?;

    Some((screen_type, category))
}

// StoryManager.StoryId is the story the game is currently playing. Some(0)
// means idle; None means the lookup is unavailable on this build.
fn current_story_id(api: &HachimiApi) -> Option<i32> {
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;
    let class = content.story_manager_class?;
    let getter = content.get_story_id?;

    let story_manager = unsafe { (api.il2cpp_get_singleton_like_instance)(class as *mut c_void) };
    if story_manager.is_null() {
        return None;
    }

    runtime
        .invoke_i32(api, getter, story_manager, "StoryManager.get_StoryId")
        .ok()
}

// The sticky TempData story pointers: (extra current model, event current model).
// The extra field is typed as IStoryDataStoryModel, so an event story played
// from the Extra menu puts the same object in both fields.
fn story_temp_models(api: &HachimiApi) -> Option<(*mut c_void, *mut c_void)> {
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;
    let get_field_value = api.il2cpp_get_field_value?;

    let temp_data = unsafe {
        (api.il2cpp_get_singleton_like_instance)(content.temp_data_class as *mut c_void)
    };
    if temp_data.is_null() {
        return None;
    }

    let read_pointer = |parent: *mut c_void, field: usize| -> *mut c_void {
        let mut value: *mut c_void = ptr::null_mut();
        unsafe {
            get_field_value(
                parent,
                field as *mut c_void,
                (&mut value as *mut *mut c_void).cast::<c_void>(),
            );
        }
        value
    };

    let extra_temp = read_pointer(temp_data, content.story_extra_temp_data_field?);
    let event_temp = read_pointer(temp_data, content.story_event_temp_data_field);
    let extra_model = if extra_temp.is_null() {
        ptr::null_mut()
    } else {
        read_pointer(extra_temp, content.current_extra_story_data_field?)
    };
    let event_model = if event_temp.is_null() {
        ptr::null_mut()
    } else {
        read_pointer(event_temp, content.current_story_event_story_field)
    };

    Some((extra_model, event_model))
}

// Playback title for Extra / Story Event stories. Both TempData pointers are
// sticky, so StoryManager.StoryId decides whether anything is playing at all;
// the pointers only decide which story type it is.
fn story_playback_state(api: &HachimiApi) -> Option<String> {
    let Some((extra_model, event_model)) = story_temp_models(api) else {
        // Extra lookups unavailable: keep the previous event-only behaviour.
        return fetch_event_story_playback_state(api);
    };

    if current_story_id(api) == Some(0) {
        return None;
    }

    // An extra model that is not the event row itself means the Anniversary
    // chain owns the playback; the event row is the same object when an event
    // story was started from the Extra menu.
    if !extra_model.is_null() && extra_model != event_model {
        if let Some(state) = fetch_extra_story_state(api) {
            return Some(state);
        }
    }
    if !event_model.is_null() {
        if let Some(state) = fetch_event_story_playback_state(api) {
            return Some(state);
        }
    }
    None
}

// TODO(diagnostic): remove once the extra/event discriminator is confirmed in
// game. One line per distinct story-context tuple.
fn probe_story_context(api: &HachimiApi, view_id: i32) {
    let Some(runtime) = RUNTIME.get() else {
        return;
    };
    let Some(content) = runtime.screen_content.as_ref() else {
        return;
    };
    let Some(get_field_value) = api.il2cpp_get_field_value else {
        return;
    };
    let Some((extra_model, event_model)) = story_temp_models(api) else {
        return;
    };

    let ids = |model: *mut c_void, record: Option<usize>, story: Option<usize>| -> (i32, i32) {
        if model.is_null() {
            return (-1, -1);
        }
        (
            record
                .map(|field| read_field_i32(get_field_value, model, field))
                .unwrap_or(-1),
            story
                .map(|field| read_field_i32(get_field_value, model, field))
                .unwrap_or(-1),
        )
    };

    let (extra_record, extra_story) = ids(
        extra_model,
        content.story_extra_record_id_field,
        content.story_extra_story_id1_field,
    );
    let (event_record, event_story) = ids(
        event_model,
        content.story_event_record_id_field,
        content.story_event_story_id1_field,
    );
    let story_id = current_story_id(api).unwrap_or(-1);

    let key = (view_id, story_id, extra_record, event_record);
    let Ok(mut last) = LAST_STORY_PROBE.lock() else {
        return;
    };
    if *last == Some(key) {
        return;
    }
    *last = Some(key);

    let extra_screen = if view_id == 3400 {
        extra_story_screen(api)
            .map(|(screen_type, category)| format!("{screen_type}/{category}"))
            .unwrap_or_else(|| "-".to_owned())
    } else {
        // Only ViewId 3400 is guaranteed to hold the EpisodeExtra controller;
        // reading its _model anywhere else would be a foreign-object read.
        "-".to_owned()
    };

    hachimi::log_info(format!(
        "StoryProbe: view={view_id} story_id={story_id} extra=(id={extra_record} sid={extra_story}) event=(id={event_record} sid={event_story}) extra_screen={extra_screen}"
    ));
}

// Story Event playback state: "{EventName} Episode {n} | {EpisodeTitle}".
fn fetch_event_story_playback_state(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;
    let get_field_value = api.il2cpp_get_field_value?;

    let temp_data = unsafe {
        (api.il2cpp_get_singleton_like_instance)(content.temp_data_class as *mut c_void)
    };
    if temp_data.is_null() {
        return None;
    }

    let mut event_temp: *mut c_void = ptr::null_mut();
    unsafe {
        get_field_value(
            temp_data,
            content.story_event_temp_data_field as *mut c_void,
            (&mut event_temp as *mut *mut c_void).cast::<c_void>(),
        );
    }
    if event_temp.is_null() {
        return None;
    }

    let mut current_story: *mut c_void = ptr::null_mut();
    unsafe {
        get_field_value(
            event_temp,
            content.current_story_event_story_field as *mut c_void,
            (&mut current_story as *mut *mut c_void).cast::<c_void>(),
        );
    }
    if current_story.is_null() {
        return None;
    }

    let story_event_id = content
        .story_event_id_field
        .map(|field| read_field_i32(get_field_value, current_story, field))
        .unwrap_or(0);
    let episode_index = content
        .story_event_episode_index_field
        .map(|field| read_field_i32(get_field_value, current_story, field))
        .unwrap_or(0);

    let series = if story_event_id > 0 {
        let mut id_argument = story_event_id;
        let mut params = [(&mut id_argument as *mut i32).cast::<c_void>()];
        runtime
            .invoke(
                content.get_event_name,
                ptr::null_mut(),
                &mut params,
                "StoryEventUtil.GetEventName",
            )
            .ok()
            .filter(|value| !value.is_null())
            .and_then(|value| {
                il2cpp_string_to_rust(api, value, "story event name").ok()
            })
    } else {
        None
    };

    let title = read_invoked_string(
        runtime,
        api,
        content.get_story_event_story_title,
        current_story,
        "MasterStoryEventStoryData.StoryEventStoryData.get_Title",
    );

    compose_story_state(series, Some(episode_index), title)
}

// Extra Story playback state: "{ExtraName} Episode {n} | {EpisodeTitle}".
fn fetch_extra_story_state(api: &HachimiApi) -> Option<String> {
    let runtime = RUNTIME.get()?;
    let content = runtime.screen_content.as_ref()?;
    let get_field_value = api.il2cpp_get_field_value?;

    let temp_data = unsafe {
        (api.il2cpp_get_singleton_like_instance)(content.temp_data_class as *mut c_void)
    };
    if temp_data.is_null() {
        return None;
    }

    let story_extra_field = content.story_extra_temp_data_field?;
    let mut extra_temp: *mut c_void = ptr::null_mut();
    unsafe {
        get_field_value(
            temp_data,
            story_extra_field as *mut c_void,
            (&mut extra_temp as *mut *mut c_void).cast::<c_void>(),
        );
    }
    if extra_temp.is_null() {
        return None;
    }

    let current_field = content.current_extra_story_data_field?;
    let mut current_story: *mut c_void = ptr::null_mut();
    unsafe {
        get_field_value(
            extra_temp,
            current_field as *mut c_void,
            (&mut current_story as *mut *mut c_void).cast::<c_void>(),
        );
    }
    if current_story.is_null() {
        return None;
    }

    let story_extra_id = content
        .story_extra_id_field
        .map(|field| read_field_i32(get_field_value, current_story, field))
        .unwrap_or(0);
    let episode_index = content
        .story_extra_episode_index_field
        .map(|field| read_field_i32(get_field_value, current_story, field))
        .unwrap_or(0);

    let read_series = |model: *mut c_void| -> Option<String> {
        let getter = content.get_story_model_title?;
        let mut id_argument = story_extra_id;
        let mut params = [(&mut id_argument as *mut i32).cast::<c_void>()];
        runtime
            .invoke(
                getter,
                model,
                &mut params,
                "WorkExtraStoryData.StoryModelBase.GetStoryTitle",
            )
            .ok()
            .filter(|value| !value.is_null())
            .and_then(|value| il2cpp_string_to_rust(api, value, "extra story series name").ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };

    let series = if story_extra_id > 0 {
        let direct_model = content.wowk_extra_model_field.and_then(|field| {
            let mut model: *mut c_void = ptr::null_mut();
            unsafe {
                get_field_value(
                    extra_temp,
                    field as *mut c_void,
                    (&mut model as *mut *mut c_void).cast::<c_void>(),
                );
            }
            (!model.is_null()).then_some(model)
        });

        direct_model
            .and_then(|model| read_series(model))
            .or_else(|| {
                let get_data = content.get_extra_story_data?;
                let get_model = content.get_extra_model?;
                let work_data_manager = unsafe {
                    (api.il2cpp_get_singleton_like_instance)(
                        content.work_data_manager_class as *mut c_void,
                    )
                };
                if work_data_manager.is_null() {
                    return None;
                }
                let extra_story_data = runtime
                    .invoke_object(
                        get_data,
                        work_data_manager,
                        &mut [],
                        "WorkDataManager.get_ExtraStoryData",
                    )
                    .ok()?;
                if extra_story_data.is_null() {
                    return None;
                }
                let model = runtime
                    .invoke_object(
                        get_model,
                        extra_story_data,
                        &mut [],
                        "WorkExtraStoryData.get_ExtraModel",
                    )
                    .ok()?;
                if model.is_null() {
                    return None;
                }
                read_series(model)
            })
    } else {
        None
    };

    let title = content.get_story_extra_story_title.and_then(|getter| {
        read_invoked_string(
            runtime,
            api,
            getter,
            current_story,
            "MasterStoryExtraStoryData.StoryExtraStoryData.get_Title",
        )
    });

    compose_story_state(series, Some(episode_index), title)
}

fn fetch_circle_name(api: &HachimiApi) -> Option<String> {
    const OP: &str = "circle name";
    let runtime = RUNTIME.get()?;
    let extras = runtime.screen_extras.as_ref()?;

    let circle = runtime.invoke_object(
        extras.get_circle_data,
        ptr::null_mut(),
        &mut [],
        "WorkDataManager.get_CircleData",
    ).ok()?;
    if circle.is_null() {
        return None;
    }

    let name_object = runtime.invoke_object(
        extras.get_circle_name,
        circle,
        &mut [],
        "WorkCircleData.get_CircleName",
    ).ok()?;
    if name_object.is_null() {
        return None;
    }

    let name = il2cpp_string_to_rust(api, name_object, OP).ok()?;
    if name.trim().is_empty() {
        None
    } else {
        Some(name)
    }
}

fn champions_league_name(league_id: i32) -> Option<&'static str> {
    let name = match league_id {
        1 => "Open",
        2 => "Grade",
        _ => return None,
    };
    Some(name)
}

fn il2cpp_string_to_rust(
    api: &HachimiApi,
    string: *mut c_void,
    display_name: &'static str,
) -> Result<String, String> {
    let length = unsafe { (api.il2cpp_string_length)(string) };
    if !(0..=MAX_DISPLAY_STRING_UTF16_LENGTH).contains(&length) {
        return Err(format!("invalid {display_name} length: {length}"));
    }
    if length == 0 {
        return Ok(String::new());
    }

    let chars = unsafe { (api.il2cpp_string_chars)(string) };
    if chars.is_null() {
        return Err(format!("{display_name} UTF-16 data is null"));
    }

    let utf16 = unsafe { std::slice::from_raw_parts(chars, length as usize) };
    String::from_utf16(utf16)
        .map_err(|error| format!("{display_name} is not valid UTF-16: {error}"))
}

static RUNTIME: OnceLock<TelemetryRuntime> = OnceLock::new();
static LATEST: Mutex<GameSnapshot> = Mutex::new(GameSnapshot::Unavailable);
static SAMPLE_PENDING: AtomicBool = AtomicBool::new(false);
static READ_STATUS: AtomicU8 = AtomicU8::new(READ_STATUS_UNKNOWN);

pub fn initialize(api: &HachimiApi) -> Result<(), String> {
    let runtime = TelemetryRuntime::resolve(api)?;
    RUNTIME
        .set(runtime)
        .map_err(|_| "IL2CPP telemetry runtime is already initialized".to_owned())
}

pub fn start_sampler() -> Result<(), String> {
    let Some(api) = hachimi::api().copied() else {
        return Err("Hachimi API is not initialized".to_owned());
    };

    let main_thread = unsafe { (api.il2cpp_get_main_thread)() };
    if main_thread.is_null() {
        return Err("Hachimi could not locate Unity's main IL2CPP thread".to_owned());
    }

    thread::Builder::new()
        .name("HorseGirlTelemetry".into())
        .spawn(move || sampler_loop(api))
        .map(|_| ())
        .map_err(|error| format!("failed to start telemetry sampler: {error}"))
}

pub fn snapshot() -> GameSnapshot {
    match LATEST.lock() {
        Ok(latest) => latest.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

// Last successfully decrypted trainer name, if the telemetry chain resolved.
pub(crate) fn player_name() -> Option<String> {
    match PLAYER_NAME.lock() {
        Ok(name) => name.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn sampler_loop(api: HachimiApi) {
    loop {
        if SAMPLE_PENDING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let main_thread = unsafe { (api.il2cpp_get_main_thread)() };
            if main_thread.is_null() {
                report_read_error("Unity's main IL2CPP thread became unavailable".to_owned());
                SAMPLE_PENDING.store(false, Ordering::Release);
            } else {
                unsafe {
                    (api.il2cpp_schedule_on_thread)(main_thread, collect_on_main_thread);
                }
            }
        }

        thread::sleep(SAMPLE_INTERVAL);
    }
}

unsafe extern "C" fn collect_on_main_thread() {
    struct PendingSampleGuard;

    impl Drop for PendingSampleGuard {
        fn drop(&mut self) {
            SAMPLE_PENDING.store(false, Ordering::Release);
        }
    }

    let _pending_guard = PendingSampleGuard;
    let result = catch_unwind(AssertUnwindSafe(read_on_main_thread));

    match result {
        Ok(Ok(snapshot)) => store_snapshot(snapshot),
        Ok(Err(error)) => report_read_error(error),
        Err(_) => report_read_error("panic while reading IL2CPP telemetry".to_owned()),
    }
}

fn read_on_main_thread() -> Result<GameSnapshot, String> {
    let api = hachimi::api().ok_or_else(|| "Hachimi API is unavailable".to_owned())?;
    let runtime = RUNTIME
        .get()
        .ok_or_else(|| "IL2CPP telemetry runtime is unavailable".to_owned())?;
    runtime.read(api)
}

fn store_snapshot(snapshot: GameSnapshot) {
    let new_status = if matches!(snapshot, GameSnapshot::Training(_)) {
        READ_STATUS_AVAILABLE
    } else {
        READ_STATUS_UNAVAILABLE
    };
    let previous_status = READ_STATUS.swap(new_status, Ordering::AcqRel);

    match LATEST.lock() {
        Ok(mut latest) => *latest = snapshot.clone(),
        Err(poisoned) => *poisoned.into_inner() = snapshot.clone(),
    }

    if previous_status != new_status {
        if let GameSnapshot::Training(snapshot) = &snapshot {
            hachimi::log_info(format!(
                "Live training telemetry available for {}",
                snapshot.character_name
            ));
        } else if previous_status == READ_STATUS_AVAILABLE {
            hachimi::log_info("No active career; Discord training activity cleared");
        }
    }
}

fn report_read_error(error: String) {
    match LATEST.lock() {
        Ok(mut latest) => *latest = GameSnapshot::Unavailable,
        Err(poisoned) => *poisoned.into_inner() = GameSnapshot::Unavailable,
    }

    if READ_STATUS.swap(READ_STATUS_ERROR, Ordering::AcqRel) != READ_STATUS_ERROR {
        hachimi::log_warn(format!("Training telemetry unavailable: {error}"));
    }
}

fn require_class(
    api: &HachimiApi,
    image: *const c_void,
    namespace: &CStr,
    class_name: &CStr,
) -> Result<usize, String> {
    let class = unsafe { (api.il2cpp_get_class)(image, namespace.as_ptr(), class_name.as_ptr()) };
    if class.is_null() {
        Err(format!(
            "IL2CPP class is unavailable: {}.{}",
            namespace.to_string_lossy(),
            class_name.to_string_lossy()
        ))
    } else {
        Ok(class as usize)
    }
}

fn require_method(
    api: &HachimiApi,
    class: usize,
    method_name: &CStr,
    argument_count: i32,
    display_name: &'static str,
) -> Result<usize, String> {
    let method = unsafe {
        (api.il2cpp_get_method)(class as *mut c_void, method_name.as_ptr(), argument_count)
    };
    if method.is_null() {
        Err(format!("IL2CPP method is unavailable: {display_name}"))
    } else {
        Ok(method as usize)
    }
}

fn require_nested_class(
    api: &HachimiApi,
    parent_class: usize,
    class_name: &CStr,
    display_name: &'static str,
) -> Result<usize, String> {
    let class =
        unsafe { (api.il2cpp_find_nested_class)(parent_class as *mut c_void, class_name.as_ptr()) };
    if class.is_null() {
        Err(format!(
            "IL2CPP nested class is unavailable: {display_name}"
        ))
    } else {
        Ok(class as usize)
    }
}

fn require_field(
    api: &HachimiApi,
    class: usize,
    field_name: &CStr,
    display_name: &'static str,
) -> Result<usize, String> {
    let get_field = api
        .il2cpp_get_field_from_name
        .ok_or_else(|| "Hachimi field lookup API is unavailable".to_owned())?;
    let field = unsafe { get_field(class as *mut c_void, field_name.as_ptr()) };
    if field.is_null() {
        Err(format!("IL2CPP field is unavailable: {display_name}"))
    } else {
        Ok(field as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::{compose_story_state, with_story_title};

    #[test]
    fn story_title_is_appended() {
        assert_eq!(
            with_story_title("Chapter 5 Episode 12".to_owned(), Some("Come What May".to_owned())),
            "Chapter 5 Episode 12 | Come What May"
        );
        assert_eq!(
            with_story_title("Special Week Episode 7".to_owned(), Some("Food for Thought".to_owned())),
            "Special Week Episode 7 | Food for Thought"
        );
    }

    #[test]
    fn missing_story_title_keeps_base() {
        assert_eq!(
            with_story_title("Chapter 5 Episode 12".to_owned(), None),
            "Chapter 5 Episode 12"
        );
    }

    #[test]
    fn event_story_state_matches_requested_format() {
        assert_eq!(
            compose_story_state(
                Some("Happy New Future".to_owned()),
                Some(8),
                Some("Sentimental Sunrise".to_owned()),
            ),
            Some("Happy New Future Episode 8 | Sentimental Sunrise".to_owned())
        );
    }

    #[test]
    fn extra_story_state_matches_requested_format() {
        assert_eq!(
            compose_story_state(
                Some("1st Anniversary".to_owned()),
                Some(3),
                Some("Set Into Motion".to_owned()),
            ),
            Some("1st Anniversary Episode 3 | Set Into Motion".to_owned())
        );
    }

    #[test]
    fn story_state_falls_back_when_series_is_missing() {
        assert_eq!(
            compose_story_state(None, Some(8), Some("Sentimental Sunrise".to_owned())),
            Some("Episode 8 | Sentimental Sunrise".to_owned())
        );
        assert_eq!(
            compose_story_state(Some("  ".to_owned()), Some(3), None),
            Some("Episode 3".to_owned())
        );
    }

    #[test]
    fn story_state_is_none_when_everything_is_missing() {
        assert_eq!(compose_story_state(None, None, None), None);
        assert_eq!(compose_story_state(Some("".to_owned()), Some(0), Some("".to_owned())), None);
    }
}
