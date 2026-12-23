use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, State};

use crate::models::{download_verified, VerifiedDownload};
use crate::requests::{self, AiImage, AiRequests, ProgressReporter};

/**
 * The optional local engine: stable-diffusion.cpp's `sd-server.exe` (CUDA 12
 * build) runs a local model on this computer. Chroma1-HD makes new images
 * from a prompt; Qwen-Image-2.1 (or a merge of it, such as Noct Q) also
 * edits the whole image. Z-Image-Turbo makes new images in a few steps.
 * Krea 2 Noct makes photoreal images in a few steps without guidance. Wan 2.2 makes a short video clip: its image-to-video
 * model from a first picture, its text-to-video model from the prompt alone.
 * Each has its own files and settings. The engine downloads once, on first use, from a
 * pinned upstream release and is checked against its SHA-256. The model
 * files are the user's own (for example a ComfyUI models folder) and are
 * read in place. The server keeps one model loaded between images, restarts
 * for another model, and stops after some idle minutes to free the GPU memory.
 */
const ENGINE_BUILD: &str = "sdcpp-77b72a2";
const ENGINE_URL_PREFIX: &str = "https://github.com/leejet/stable-diffusion.cpp/releases/download/master-";
const ENGINE_MARKER: &str = "installed.json";
const SERVER_EXE: &str = "sd-server.exe";
const LOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL_INTERVAL: Duration = Duration::from_millis(300);
const IDLE_CHECK: Duration = Duration::from_secs(30);
const LOG_LINES: usize = 20;

/// The local models; the ids are the ones the webview uses.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum LocalModel {
    #[serde(rename = "chroma1-hd")]
    Chroma,
    #[serde(rename = "qwen-image-2.1")]
    Qwen,
    #[serde(rename = "z-image-turbo")]
    ZImage,
    #[serde(rename = "krea2-noct")]
    Krea2,
    #[serde(rename = "wan-2.2-i2v")]
    WanImage,
    #[serde(rename = "wan-2.2-t2v")]
    WanText,
}

const LOCAL_MODELS: [LocalModel; 6] = [LocalModel::Chroma, LocalModel::Krea2, LocalModel::Qwen, LocalModel::ZImage, LocalModel::WanImage, LocalModel::WanText];
/// The one Wan 2.2 entry of settings saved before image-to-video and text-to-video had their own files.
const OLD_WAN_KEY: &str = "wan-2.2";

impl LocalModel {
    fn name(self) -> &'static str {
        match self {
            Self::Chroma => "Chroma1-HD",
            Self::Qwen => "Qwen-Image-2.1",
            Self::ZImage => "Z-Image-Turbo",
            Self::Krea2 => "Krea 2 Noct",
            Self::WanImage => "Wan 2.2 image-to-video",
            Self::WanText => "Wan 2.2 text-to-video",
        }
    }

    /// Wan 2.2 makes video clips only; the other models make images only.
    fn video(self) -> bool {
        matches!(self, Self::WanImage | Self::WanText)
    }

    /// Wan 2.2 image-to-video starts a clip from a picture; text-to-video uses the prompt alone.
    fn starts_from_picture(self) -> bool {
        self == Self::WanImage
    }

    /**
     * Chroma reads a T5 text encoder and Wan 2.2 reads UMT5; Qwen-Image-2.1
     * reads Qwen3-VL, which also sees the image to edit, Z-Image-Turbo
     * reads Qwen3 4B, and Krea 2 Noct reads Qwen3-VL 4B.
     */
    fn encoder_flag(self) -> &'static str {
        match self {
            Self::Chroma | Self::WanImage | Self::WanText => "--t5xxl",
            Self::Qwen | Self::ZImage | Self::Krea2 => "--llm",
        }
    }

    /// Only Qwen-Image-2.1 edits an image; Chroma, Z-Image-Turbo and Krea 2 Noct make new images only.
    fn edits(self) -> bool {
        self == Self::Qwen
    }

    /**
     * The guidance: SwarmUI's 3.5 gives Chroma photo results, and Noct Q's
     * author uses 3 with the negative prompt. Z-Image-Turbo learned to work
     * without guidance, so its scale is 1; the negative prompt then has no
     * effect. Krea 2 Noct is a Turbo merge made for CFG 1 too.
     */
    fn cfg_scale(self) -> f64 {
        match self {
            Self::Chroma | Self::WanImage | Self::WanText => 3.5,
            Self::Qwen => 3.0,
            Self::ZImage | Self::Krea2 => 1.0,
        }
    }

    /**
     * Chroma1-HD's intended flow shift, as ComfyUI and SwarmUI use it; the
     * engine's automatic shift is higher and gives soft, airbrushed images.
     * Qwen-Image-2.1, Z-Image-Turbo and Krea 2 Noct use the engine's own shift.
     */
    fn flow_shift(self) -> Option<f64> {
        match self {
            Self::Chroma => Some(1.0),
            Self::Qwen | Self::ZImage | Self::Krea2 | Self::WanImage | Self::WanText => None,
        }
    }

    /**
     * The words a new image's prompt starts with. Chroma learned from many
     * anime and furry drawings, so a prompt without a style often comes out
     * drawn; "A photo." makes photos the norm. Qwen-Image-2.1 and Krea 2
     * Noct draw photos without help.
     */
    fn default_prompt_prefix(self) -> &'static str {
        match self {
            Self::Chroma => "A photo.",
            Self::Qwen | Self::ZImage | Self::Krea2 | Self::WanImage | Self::WanText => "",
        }
    }

    /// Beta is what SwarmUI and ComfyUI use for Chroma; Noct Q and Z-Image-Turbo use Simple, as ComfyUI does; Krea 2 Noct uses Discrete, as the engine's Krea2 template does.
    fn default_scheduler(self) -> &'static str {
        match self {
            Self::Chroma => "beta",
            Self::Krea2 => "discrete",
            Self::Qwen | Self::ZImage | Self::WanImage | Self::WanText => "simple",
        }
    }

    fn model_args(self) -> Option<&'static str> {
        match self {
            Self::Chroma => Some("chroma_use_dit_mask=false"),
            Self::Qwen | Self::ZImage | Self::Krea2 | Self::WanImage | Self::WanText => None,
        }
    }

    /// Sampling steps for each quality (the webview shows the same values). Z-Image-Turbo and Krea 2 Noct are made for 8 steps.
    fn steps(self, quality: &str) -> u32 {
        match (self, quality) {
            (Self::ZImage, "low") => 6,
            (Self::ZImage, "high") => 12,
            (Self::ZImage, _) => 8,
            (Self::Krea2, "low") => 6,
            (Self::Krea2, "high") => 12,
            (Self::Krea2, _) => 8,
            (Self::Chroma, "low") => 20,
            (Self::Chroma, "high") => 40,
            (Self::Chroma, _) => 30,
            (Self::Qwen, "low") => 16,
            (Self::Qwen, "high") => 35,
            (Self::Qwen, _) => 25,
            (Self::WanImage | Self::WanText, _) => VIDEO_STEPS,
        }
    }

    /// A LoRA's starting strength: a little below full for the photo-style LoRAs of the image models, full for Wan 2.2's LoRAs.
    fn default_lora_strength(self) -> f64 {
        if self.video() {
            1.0
        } else {
            DEFAULT_LORA_STRENGTH
        }
    }

    /// What every image or clip avoids in a new config. Z-Image-Turbo and Krea 2 Noct have none: they run without guidance, so the engine ignores it.
    fn default_negative_prompt(self) -> &'static str {
        match self {
            Self::ZImage | Self::Krea2 => "",
            Self::WanImage | Self::WanText => DEFAULT_VIDEO_NEGATIVE_PROMPT,
            Self::Chroma | Self::Qwen => DEFAULT_NEGATIVE_PROMPT,
        }
    }
}

struct EngineZip {
    name: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
}

/// The engine release that `ENGINE_ZIPS` downloads; a layer's settings name it, since another release can draw a different image.
const ENGINE_RELEASE: &str = "stable-diffusion.cpp master-1024-77b72a2";

const ENGINE_ZIPS: [EngineZip; 2] = [
    EngineZip {
        name: "sd-master-77b72a2-bin-win-cuda12-x64.zip",
        url: "https://github.com/leejet/stable-diffusion.cpp/releases/download/master-1024-77b72a2/sd-master-77b72a2-bin-win-cuda12-x64.zip",
        size: 350_857_718,
        sha256: "e60e538b86ecd47d8e141297fa45734125fdf97925d8ed3b49acb1397b5ee90b",
    },
    EngineZip {
        name: "cudart-sd-bin-win-cu12-x64.zip",
        url: "https://github.com/leejet/stable-diffusion.cpp/releases/download/master-1024-77b72a2/cudart-sd-bin-win-cu12-x64.zip",
        size: 563_452_046,
        sha256: "fe20366827d357c00797eebb58244dddab7fd9a348d70090c3871004c320f38d",
    },
];

/// A LoRA file with a strength: 1 is full strength.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LoraChoice {
    file: String,
    strength: f64,
    /// Wan 2.2 only: the LoRA is for the high-noise model; without it, for the low-noise model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    high_noise: bool,
}

/// One local model's files and image settings.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelConfig {
    /// The model's LoRA library: the files the user can choose from for an image or clip, each with its starting strength.
    loras: Vec<LoraChoice>,
    /// The library LoRAs that the next images or clips use, each at the strength chosen in the prompt bar or the video window.
    chosen_loras: Vec<LoraChoice>,
    /// For Wan 2.2, the low-noise model: it finishes the clip that the high-noise model starts.
    diffusion_model: String,
    /// Wan 2.2 only: the high-noise model, which makes the first sampling steps.
    high_noise_model: String,
    text_encoder: String,
    vae: String,
    /// What every image avoids; both models use real guidance, so this changes the result a lot.
    negative_prompt: String,
    /// The words before each new image's prompt; none in a saved file means the model's default.
    #[serde(default)]
    prompt_prefix: Option<String>,
    /// The engine's sampler name, such as `euler` or `dpm++2m`.
    sampler: String,
    /// The engine's scheduler name, such as `beta`.
    scheduler: String,
    /// The one LoRA of older settings (for Wan 2.2, the low-noise model's), which `tidy_loras` moves to `loras`; empty means none.
    lora: String,
    /// How strongly the LoRA applies: 1 is full strength, 0 turns it off.
    lora_strength: f64,
    /// Wan 2.2 only: the high-noise model's one LoRA of older settings, which `tidy_loras` moves to `loras`; empty means none.
    high_noise_lora: String,
    /// How strongly the high-noise LoRA applies.
    high_noise_lora_strength: f64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalConfig {
    /// Minutes without a job before the engine stops and frees the GPU memory.
    idle_minutes: u32,
    models: BTreeMap<LocalModel, ModelConfig>,
}

/**
 * The default negative prompt: it steers Chroma to a realistic photo, away
 * from drawn styles and smooth, airbrushed skin, and against bad hands and
 * bodies. It leaves out "ugly" and "deformed", which push faces toward a
 * retouched beauty look.
 */
const DEFAULT_NEGATIVE_PROMPT: &str = "cartoon, anime, illustration, drawing, painting, 3d render, cgi, airbrushed, plastic skin, overly smooth skin, \
     oversaturated, low quality, blurry, out of focus, jpeg artifacts, \
     bad anatomy, extra fingers, missing fingers, fused fingers, malformed hands, extra limbs, missing limbs";
/**
 * Wan 2.2's default negative prompt: its makers' list, in English. It works
 * against still pictures, washed-out colors, and bad hands and bodies.
 */
const DEFAULT_VIDEO_NEGATIVE_PROMPT: &str = "oversaturated colors, overexposed, static, blurry details, subtitles, artwork, painting, still picture, overall gray, \
     worst quality, low quality, jpeg artifacts, ugly, incomplete, extra fingers, poorly drawn hands, poorly drawn faces, deformed, disfigured, \
     malformed limbs, fused fingers, motionless frame, cluttered background, three legs, many people in the background, walking backwards";
/// Sampling steps for one clip, shared by Wan 2.2's two models.
const VIDEO_STEPS: u32 = 20;
/// Wan 2.2 makes 16 pictures for each second.
const VIDEO_FPS: u32 = 16;
/// The longest clip: 5 seconds, the length Wan 2.2 learned from.
const MAX_VIDEO_FRAMES: u32 = 81;
/// A LoRA's starting strength: a little below full, as photo-style LoRAs such as FineArtPhoto suggest.
const DEFAULT_LORA_STRENGTH: f64 = 0.75;
/// The earlier default; a saved copy of it becomes the new default.
const OLD_DEFAULT_NEGATIVE_PROMPT: &str = "low quality, ugly, unfinished, out of focus, deformed, disfigure, blurry, smudged, restricted palette, flat colors, \
     bad anatomy, incorrect anatomy, extra fingers, missing fingers, fused fingers, malformed hands, extra limbs, missing limbs";

impl ModelConfig {
    fn defaults(model: LocalModel) -> Self {
        Self {
            loras: Vec::new(),
            chosen_loras: Vec::new(),
            diffusion_model: String::new(),
            high_noise_model: String::new(),
            text_encoder: String::new(),
            vae: String::new(),
            negative_prompt: model.default_negative_prompt().into(),
            prompt_prefix: Some(model.default_prompt_prefix().into()),
            sampler: "euler".into(),
            scheduler: model.default_scheduler().into(),
            lora: String::new(),
            lora_strength: model.default_lora_strength(),
            high_noise_lora: String::new(),
            high_noise_lora_strength: model.default_lora_strength(),
        }
    }

    /// The model files that are not set or do not exist, by name. A LoRA is optional, so it counts only when set.
    fn missing(&self, model: LocalModel) -> Vec<&'static str> {
        let diffusion: &[(&String, &'static str)] = if model.video() {
            &[(&self.diffusion_model, "low-noise model"), (&self.high_noise_model, "high-noise model")]
        } else {
            &[(&self.diffusion_model, "diffusion model")]
        };
        let mut missing: Vec<&'static str> = diffusion
            .iter()
            .copied()
            .chain([(&self.text_encoder, "text encoder"), (&self.vae, "VAE")])
            .filter(|(path, _)| path.trim().is_empty() || !Path::new(path.as_str()).is_file())
            .map(|(_, name)| name)
            .collect();
        let lost = |path: &str| !path.trim().is_empty() && !Path::new(path.trim()).is_file();
        if self.loras.iter().map(|lora| &lora.file).chain([&self.lora, &self.high_noise_lora]).any(|file| lost(file)) {
            missing.push("LoRA");
        }
        missing
    }

    /**
     * The folder the engine reads LoRAs from, when a LoRA is set. The engine
     * has one LoRA folder: for LoRAs in different folders, it is the
     * nearest folder that holds them all. The whole library counts, so the
     * folder stays the same when the user chooses other LoRAs for an image.
     */
    fn lora_dir(&self) -> Option<PathBuf> {
        let folders: Vec<&Path> = [&self.lora, &self.high_noise_lora]
            .into_iter()
            .chain(self.loras.iter().chain(&self.chosen_loras).map(|lora| &lora.file))
            .filter(|path| !path.trim().is_empty())
            .filter_map(|path| Path::new(path.trim()).parent())
            .collect();
        let shared = folders.first()?.ancestors().find(|folder| folders.iter().all(|other| other.starts_with(folder)))?;
        Some(shared.to_path_buf())
    }

    /// A LoRA's name for the engine: its path from the LoRA folder, with forward slashes. None when the LoRA is not set.
    fn lora_name(&self, lora: &str) -> Option<String> {
        if lora.trim().is_empty() {
            return None;
        }
        let inside = Path::new(lora.trim()).strip_prefix(self.lora_dir()?).ok()?;
        Some(inside.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"))
    }

    /**
     * The LoRA list of a job: the chosen LoRAs of the library, each for the
     * model or, with Wan 2.2, for its low-noise or high-noise model. The one
     * LoRA of older settings comes after them. A LoRA of strength 0 is left out.
     */
    fn job_loras(&self) -> Vec<Value> {
        self.chosen_loras
            .iter()
            .map(|lora| (&lora.file, lora.strength, lora.high_noise))
            .chain([(&self.lora, self.lora_strength, false), (&self.high_noise_lora, self.high_noise_lora_strength, true)])
            .filter(|(_, strength, _)| *strength != 0.0)
            .filter_map(|(lora, strength, high_noise)| {
                let name = self.lora_name(lora)?;
                Some(if high_noise {
                    json!({ "path": name, "multiplier": strength, "is_high_noise": true })
                } else {
                    json!({ "path": name, "multiplier": strength })
                })
            })
            .collect()
    }

    /**
     * Makes the LoRA settings consistent. The one LoRA of older settings
     * (Wan 2.2 had one for each of its two models) goes to the library and
     * stays chosen, so the next image or clip is as before. A chosen LoRA
     * that is no longer in the library is removed. Only Wan 2.2 has a
     * high-noise model, and the library says which model a LoRA is for.
     */
    fn tidy_loras(&mut self, model: LocalModel) {
        let low = (std::mem::take(&mut self.lora), self.lora_strength, false);
        let high = (std::mem::take(&mut self.high_noise_lora), self.high_noise_lora_strength, true);
        for (file, strength, high_noise) in [low, high] {
            if !file.trim().is_empty() && !self.loras.iter().any(|lora| lora.file == file) {
                let old = LoraChoice { file, strength, high_noise };
                self.loras.push(old.clone());
                self.chosen_loras.push(old);
            }
        }
        self.loras.retain(|lora| !lora.file.trim().is_empty());
        let mut seen = Vec::new();
        self.loras.retain(|lora| !seen.contains(&lora.file) && { seen.push(lora.file.clone()); true });
        for lora in &mut self.loras {
            lora.high_noise &= model.video();
        }
        let mut chosen = Vec::new();
        self.chosen_loras.retain(|lora| seen.contains(&lora.file) && !chosen.contains(&lora.file) && { chosen.push(lora.file.clone()); true });
        for lora in &mut self.chosen_loras {
            lora.high_noise = self.loras.iter().any(|item| item.file == lora.file && item.high_noise);
        }
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self::defaults(LocalModel::Chroma)
    }
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            idle_minutes: 10,
            models: LOCAL_MODELS.into_iter().map(|model| (model, ModelConfig::defaults(model))).collect(),
        }
    }
}

impl LocalConfig {
    fn model(&self, model: LocalModel) -> ModelConfig {
        self.models.get(&model).cloned().unwrap_or_else(|| ModelConfig::defaults(model))
    }
}

/**
 * The base model that a safetensors header names, from the fields that LoRA
 * trainers write: `modelspec.architecture` (for example `flux-1-dev/lora`),
 * then kohya's `ss_base_model_version`, then `base_model`, then the file
 * name of the model the LoRA was trained on. None when no field is filled in.
 */
fn header_base_model(header: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Header {
        #[serde(rename = "__metadata__", default)]
        metadata: BTreeMap<String, Value>,
    }
    let header: Header = serde_json::from_str(header).ok()?;
    ["modelspec.architecture", "ss_base_model_version", "base_model", "ss_sd_model_name"].into_iter().find_map(|key| {
        let text = header.metadata.get(key)?.as_str()?.trim();
        let text = text.strip_suffix("/lora").unwrap_or(text);
        let name = Path::new(text).file_name()?.to_string_lossy();
        let name = name.trim_end_matches(".safetensors").trim_end_matches(".gguf").trim_end_matches(".ckpt");
        (!name.is_empty() && !name.eq_ignore_ascii_case("none")).then(|| name.to_string())
    })
}

/// A safetensors header larger than this is not read.
const MAX_LORA_HEADER: u64 = 64 * 1024 * 1024;

/// The base model that a LoRA file names in its header. None for a file that is not safetensors or that names no model.
fn read_lora_base_model(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut length = [0u8; 8];
    file.read_exact(&mut length).ok()?;
    let length = u64::from_le_bytes(length);
    if length == 0 || length > MAX_LORA_HEADER {
        return None;
    }
    let mut header = String::new();
    file.take(length).read_to_string(&mut header).ok()?;
    header_base_model(&header)
}

/**
 * `read_lora_base_model`, kept for each file until the file changes: a
 * header can be some megabytes, and the settings ask again after each save.
 */
fn lora_base_model(file: &str) -> Option<String> {
    type Known = std::collections::HashMap<String, (u64, Option<std::time::SystemTime>, Option<String>)>;
    static KNOWN: std::sync::OnceLock<Mutex<Known>> = std::sync::OnceLock::new();
    let info = std::fs::metadata(file.trim()).ok()?;
    let stamp = (info.len(), info.modified().ok());
    let mut known = KNOWN.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((size, modified, base)) = known.get(file) {
        if (*size, *modified) == stamp {
            return base.clone();
        }
    }
    let base = read_lora_base_model(Path::new(file.trim()));
    known.insert(file.to_string(), (stamp.0, stamp.1, base.clone()));
    base
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalStatus {
    /// The base model that each LoRA file of the settings names in its header, by file path. A file that names none is not here.
    lora_base_models: BTreeMap<String, String>,
    engine_installed: bool,
    engine_size_bytes: u64,
    config: LocalConfig,
    /// Each model's files that are not set or not found.
    missing: BTreeMap<LocalModel, Vec<&'static str>>,
    /// The model the engine has loaded, if any.
    running: Option<LocalModel>,
    /// Each model's negative prompt in a new config, so the settings can restore it.
    default_negative_prompts: BTreeMap<LocalModel, &'static str>,
    /// Each model's prompt start in a new config, so the settings can restore it.
    default_prompt_prefixes: BTreeMap<LocalModel, &'static str>,
}

#[derive(Serialize, Default, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FoundModels {
    diffusion_model: Option<String>,
    high_noise_model: Option<String>,
    text_encoder: Option<String>,
    vae: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRequest {
    request_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalLoadRequest {
    request_id: String,
    model: LocalModel,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalGenerateRequest {
    request_id: String,
    model: LocalModel,
    prompt: String,
    quality: String,
    size: String,
    /// The image to edit, as a PNG data URL at `size`; none makes a new image from the prompt alone.
    image: Option<String>,
    /// The seed of an earlier image, to make a similar one; none picks a new seed.
    seed: Option<u32>,
    /// A layer's saved settings (see `job_recipe`) to use in place of Settings → Local for this one job.
    recipe: Option<JobRecipe>,
}

/**
 * The part of a saved recipe that replaces Settings → Local for one job: the
 * model files, the LoRAs, the negative prompt and the sampling settings. The
 * prompt, the seed and the size come with the request itself.
 */
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRecipe {
    files: RecipeFiles,
    #[serde(default)]
    loras: Vec<RecipeLora>,
    #[serde(default)]
    negative_prompt: String,
    sampler: String,
    scheduler: String,
    steps: u32,
    cfg_scale: f64,
    flow_shift: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecipeFiles {
    diffusion_model: String,
    text_encoder: String,
    vae: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecipeLora {
    file: String,
    strength: f64,
    #[serde(default)]
    high_noise: bool,
}

/**
 * The model settings of a recipe: its files, LoRAs, negative prompt, sampler
 * and scheduler over the model's own settings. It has no prompt start, since
 * the recipe's prompt already includes it. Each file must be on this
 * computer; the engine uses one LoRA for each model.
 */
fn recipe_files(base: &ModelConfig, recipe: &JobRecipe) -> Result<ModelConfig, String> {
    if !(1..=200).contains(&recipe.steps) || !recipe.cfg_scale.is_finite() {
        return Err("The saved settings have steps or a CFG scale that the engine cannot use.".into());
    }
    let mut files = ModelConfig {
        diffusion_model: recipe.files.diffusion_model.clone(),
        text_encoder: recipe.files.text_encoder.clone(),
        vae: recipe.files.vae.clone(),
        negative_prompt: recipe.negative_prompt.clone(),
        prompt_prefix: Some(String::new()),
        sampler: recipe.sampler.clone(),
        scheduler: recipe.scheduler.clone(),
        chosen_loras: Vec::new(),
        lora: String::new(),
        lora_strength: 0.0,
        high_noise_lora: String::new(),
        high_noise_lora_strength: 0.0,
        ..base.clone()
    };
    for lora in &recipe.loras {
        files.chosen_loras.push(LoraChoice { file: lora.file.clone(), strength: lora.strength, high_noise: lora.high_noise });
    }
    let lora_files = recipe.loras.iter().map(|lora| lora.file.as_str());
    for path in [files.diffusion_model.as_str(), files.text_encoder.as_str(), files.vae.as_str()].into_iter().chain(lora_files) {
        if path.trim().is_empty() || !Path::new(path.trim()).is_file() {
            let name = if path.trim().is_empty() { "a model file with no name" } else { path };
            return Err(format!("The saved settings use {name}, which is not on this computer."));
        }
    }
    Ok(files)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalVideoRequest {
    request_id: String,
    /// Wan 2.2 image-to-video or text-to-video.
    model: LocalModel,
    prompt: String,
    /// Width and height of the clip, such as `832x480`.
    size: String,
    /// How many pictures the clip has: a multiple of 4, plus 1.
    frames: u32,
    /// The first picture, as a PNG data URL at `size`. Text-to-video does not use it.
    image: Option<String>,
    /**
     * A `.webm` file in a folder the user chose. With it, the clip goes to
     * that file and is not the video window's current clip.
     */
    save_to: Option<String>,
}

/// A finished clip; the video window reads its WebM bytes with `video_read`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalClip {
    fps: u64,
    frame_count: u64,
}

/// The last lines the engine printed, to explain a failed start.
#[derive(Default)]
struct ServerLog(VecDeque<String>);

/**
 * True while a request with no window loads the model. Each line that the
 * engine writes then goes to the program that started Image Sage, so that
 * program can record why a load failed or never ended. It is false again
 * before the engine gets the prompt, so no line can hold the prompt.
 */
static ECHO_ENGINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl ServerLog {
    fn record(&mut self, line: &str) {
        let line = line.trim_end_matches("\u{1b}[K").trim();
        /* Progress bars redraw one line many times; they explain nothing. */
        if line.is_empty() || line.starts_with('|') {
            return;
        }
        if ECHO_ENGINE.load(std::sync::atomic::Ordering::SeqCst) {
            tell(json!({ "event": "engine", "line": line }));
        }
        if self.0.len() == LOG_LINES {
            self.0.pop_front();
        }
        self.0.push_back(line.to_string());
    }

    fn last_error(&self) -> Option<String> {
        self.0
            .iter()
            .rev()
            .find(|line| line.starts_with("[E]"))
            .or_else(|| self.0.back())
            .cloned()
    }
}

struct Server {
    child: Child,
    port: u16,
    model: LocalModel,
    files: ModelConfig,
    idle_minutes: u32,
    ready: bool,
    busy: u32,
    last_used: Instant,
    log: Arc<Mutex<ServerLog>>,
}

impl Server {
    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The running engine, if any.
#[derive(Default, Clone)]
pub struct LocalEngine(Arc<Mutex<Option<Server>>>);

impl LocalEngine {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Server>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn engines_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|error| format!("Could not find the app data folder: {error}"))?
        .join("engines");
    std::fs::create_dir_all(&dir).map_err(|error| format!("Could not create the engines folder: {error}"))?;
    Ok(dir)
}

fn engine_installed(dir: &Path) -> bool {
    dir.join(ENGINE_MARKER).is_file() && dir.join(SERVER_EXE).is_file()
}

fn validate_engine_url(url: &str) -> Result<(), String> {
    if url.starts_with(ENGINE_URL_PREFIX) && url.ends_with(".zip") {
        Ok(())
    } else {
        Err("The engine URL is not an official stable-diffusion.cpp release.".into())
    }
}

fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|error| format!("Could not find the settings folder: {error}"))?;
    std::fs::create_dir_all(&dir).map_err(|error| format!("Could not create the settings folder: {error}"))?;
    Ok(dir.join("local-engine.json"))
}

fn load_config(app: &AppHandle) -> Result<LocalConfig, String> {
    match std::fs::read_to_string(config_path(app)?) {
        Ok(text) => Ok(parse_config(&text)),
        Err(_) => Ok(LocalConfig::default()),
    }
}

/**
 * Reads the saved settings. Settings from before the second local model
 * kept Chroma's files at the top level; they become Chroma's settings.
 * Settings with one Wan 2.2 entry give it to image-to-video or
 * text-to-video, by the `t2v` in its model file name.
 */
fn parse_config(text: &str) -> LocalConfig {
    let mut value: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    if let Some(models) = value.get_mut("models").and_then(Value::as_object_mut) {
        if let Some(old) = models.remove(OLD_WAN_KEY) {
            let text_to_video = old["diffusionModel"].as_str().is_some_and(|path| path.to_ascii_lowercase().contains("t2v"));
            let key = if text_to_video { "wan-2.2-t2v" } else { "wan-2.2-i2v" };
            models.entry(key).or_insert(old);
        }
        /*
         * A newer Image Sage can save a model that this version does not know.
         * Such an entry is left out; without this, the whole file would fail
         * to load and every model's settings would be lost.
         */
        models.retain(|key, _| serde_json::from_value::<LocalModel>(Value::String(key.clone())).is_ok());
    }
    let mut config: LocalConfig = serde_json::from_value(value.clone()).unwrap_or_default();
    if value.is_object() && value.get("models").is_none() {
        if let Ok(old) = serde_json::from_value::<ModelConfig>(value) {
            config.models.insert(LocalModel::Chroma, old);
        }
    }
    for model in LOCAL_MODELS {
        let files = config.models.entry(model).or_insert_with(|| ModelConfig::defaults(model));
        if files.negative_prompt == OLD_DEFAULT_NEGATIVE_PROMPT {
            files.negative_prompt = DEFAULT_NEGATIVE_PROMPT.into();
        }
        if files.scheduler.trim().is_empty() {
            files.scheduler = model.default_scheduler().into();
        }
        files.prompt_prefix.get_or_insert_with(|| model.default_prompt_prefix().into());
        files.tidy_loras(model);
    }
    config
}

#[tauri::command]
pub fn local_status(app: AppHandle, engine: State<'_, LocalEngine>) -> Result<LocalStatus, String> {
    let config = load_config(&app)?;
    let lora_base_models = config
        .models
        .values()
        .flat_map(|files| files.loras.iter().map(|lora| &lora.file).chain([&files.lora, &files.high_noise_lora]))
        .filter(|file| !file.trim().is_empty())
        .filter_map(|file| Some((file.clone(), lora_base_model(file)?)))
        .collect();
    Ok(LocalStatus {
        lora_base_models,
        engine_installed: engine_installed(&engines_dir(&app)?.join(ENGINE_BUILD)),
        engine_size_bytes: ENGINE_ZIPS.iter().map(|zip| zip.size).sum(),
        missing: LOCAL_MODELS.into_iter().map(|model| (model, config.model(model).missing(model))).collect(),
        config,
        running: engine.lock().as_ref().filter(|server| server.ready).map(|server| server.model),
        default_negative_prompts: LOCAL_MODELS.into_iter().map(|model| (model, model.default_negative_prompt())).collect(),
        default_prompt_prefixes: LOCAL_MODELS.into_iter().map(|model| (model, model.default_prompt_prefix())).collect(),
    })
}

/// Saves the settings. A running engine that is not busy stops when its model files change.
#[tauri::command]
pub fn local_config_set(app: AppHandle, engine: State<'_, LocalEngine>, mut config: LocalConfig) -> Result<(), String> {
    for (model, files) in &mut config.models {
        files.tidy_loras(*model);
    }
    let text = serde_json::to_string_pretty(&config).map_err(|error| format!("Could not save the settings: {error}"))?;
    std::fs::write(config_path(&app)?, text).map_err(|error| format!("Could not save the settings: {error}"))?;
    let mut slot = engine.lock();
    let stale = slot
        .as_ref()
        .is_some_and(|server| server.busy == 0 && !same_files(&server.files, &config.model(server.model)));
    if stale {
        if let Some(server) = slot.take() {
            server.stop();
        }
    } else if let Some(server) = slot.as_mut() {
        server.idle_minutes = config.idle_minutes;
    }
    Ok(())
}

/**
 * Saves which LoRAs of a model's library the next images or clips use. It
 * reads the saved settings again first, so the main window and the video
 * window do not overwrite each other's choice.
 */
#[tauri::command]
pub fn local_choose_loras(app: AppHandle, model: LocalModel, chosen: Vec<LoraChoice>) -> Result<(), String> {
    let mut config = load_config(&app)?;
    let mut files = config.model(model);
    files.chosen_loras = chosen;
    files.tidy_loras(model);
    config.models.insert(model, files);
    let text = serde_json::to_string_pretty(&config).map_err(|error| format!("Could not save the settings: {error}"))?;
    std::fs::write(config_path(&app)?, text).map_err(|error| format!("Could not save the settings: {error}"))
}

/// The engine's start settings: its model files and the LoRA folder. The LoRAs and their strength apply per job.
fn same_files(a: &ModelConfig, b: &ModelConfig) -> bool {
    let lora_dir = |files: &ModelConfig| files.lora_dir();
    a.diffusion_model == b.diffusion_model
        && a.high_noise_model == b.high_noise_model
        && a.text_encoder == b.text_encoder
        && a.vae == b.vae
        && lora_dir(a) == lora_dir(b)
}

/// Finds a local model's files in a ComfyUI folder (its root, or its `models` folder).
#[tauri::command]
pub fn local_find_models(folder: String, model: LocalModel) -> FoundModels {
    find_models(Path::new(&folder), model)
}

fn find_models(folder: &Path, model: LocalModel) -> FoundModels {
    let Some(root) = [folder.to_path_buf(), folder.join("models"), folder.join("ComfyUI").join("models")]
        .into_iter()
        .find(|candidate| ["diffusion_models", "unet", "text_encoders", "clip", "vae"].iter().any(|name| candidate.join(name).is_dir()))
    else {
        return FoundModels::default();
    };
    let model_file = |name: &str| name.ends_with(".safetensors") || name.ends_with(".gguf") || name.ends_with(".sft");
    let diffusion = ["diffusion_models", "unet", "checkpoints"];
    let encoders = ["text_encoders", "clip"];
    match model {
        LocalModel::Chroma => FoundModels {
            high_noise_model: None,
            diffusion_model: best_file(&root, &diffusion, |name| {
                (model_file(name) && name.contains("chroma")).then(|| if name.contains("hd") { 0 } else { 1 })
            }),
            text_encoder: best_file(&root, &encoders, |name| {
                (model_file(name) && name.contains("t5xxl")).then(|| if name.contains("fp16") { 0 } else if name.contains("fp8") { 2 } else { 1 })
            }),
            vae: best_file(&root, &["vae"], |name| {
                (model_file(name) && (name.starts_with("ae.") || (name.contains("flux") && name.contains("vae")))).then_some(0)
            }),
        },
        /* Noct Q comes first, then the original model; the Turbo model needs other sampling settings. */
        LocalModel::Qwen => FoundModels {
            high_noise_model: None,
            diffusion_model: best_file(&root, &diffusion, |name| {
                if !model_file(name) {
                    None
                } else if name.starts_with("noctq") {
                    Some(if name.contains("v4") { 0 } else { 1 })
                } else {
                    (name.contains("qwen_image_2.1") && !name.contains("turbo") && !name.contains("vae")).then_some(2)
                }
            }),
            text_encoder: best_file(&root, &encoders, |name| {
                (model_file(name) && name.contains("qwen3vl") && name.contains("8b")).then(|| if name.contains("int8") { 0 } else if name.contains("bf16") { 1 } else { 2 })
            }),
            vae: best_file(&root, &["vae"], |name| (model_file(name) && name.contains("qwen_image_2.1_vae")).then_some(0)),
        },
        /* Z-Image-Turbo uses Qwen3 4B as its text encoder and the FLUX VAE, as Chroma does. ZITx, a Turbo merge, comes first. */
        LocalModel::ZImage => {
            let plain = |name: &str| name.replace(['_', '-'], "");
            FoundModels {
                high_noise_model: None,
                diffusion_model: best_file(&root, &diffusion, |name| {
                    if !model_file(name) {
                        None
                    } else if name.starts_with("zitx") {
                        /*
                         * A ComfyUI GGUF file keeps `x_embedder.weight` in another shape, which
                         * the engine refuses; a copy with the shape restored has "fixed" in its name.
                         */
                        Some(if name.contains("fixed") { 0 } else { 1 })
                    } else {
                        plain(name).contains("zimageturbo").then(|| if name.contains("bf16") { 2 } else { 3 })
                    }
                }),
                text_encoder: best_file(&root, &encoders, |name| {
                    let plain = plain(name);
                    (model_file(name) && (plain.contains("qwen34b") || plain.contains("qwen3.4b"))).then_some(0)
                }),
                vae: best_file(&root, &["vae"], |name| {
                    (model_file(name) && (name.starts_with("ae.") || (name.contains("flux") && name.contains("vae")))).then_some(0)
                }),
            }
        }
        /* Krea 2 Noct uses Qwen3-VL 4B as its text encoder and the Wan 2.1 VAE (the Qwen-Image VAE). */
        LocalModel::Krea2 => FoundModels {
            high_noise_model: None,
            diffusion_model: best_file(&root, &diffusion, |name| {
                if !model_file(name) {
                    None
                } else if name.contains("kreanoct") {
                    Some(if name.contains("v4") { 0 } else { 1 })
                } else {
                    (name.contains("krea2") && !name.contains("vae")).then_some(2)
                }
            }),
            text_encoder: best_file(&root, &encoders, |name| {
                (model_file(name) && name.contains("qwen3vl") && name.contains("4b")).then(|| if name.contains("fp8") { 0 } else if name.contains("bf16") { 1 } else { 2 })
            }),
            vae: best_file(&root, &["vae"], |name| {
                (model_file(name) && (name.contains("qwen_image_vae") || name.contains("wan_2.1_vae"))).then(|| if name.contains("wan_2.1_vae") { 0 } else { 1 })
            }),
        },
        /* Each Wan 2.2 model has a low-noise and a high-noise file, with `i2v` or `t2v` in the names. */
        LocalModel::WanImage | LocalModel::WanText => {
            let kind = if model.starts_from_picture() { "i2v" } else { "t2v" };
            let part = |noise: &'static str| {
                best_file(&root, &diffusion, move |name| {
                    let plain = name.replace(['_', '-'], "");
                    (model_file(name) && plain.contains("wan2.2") && plain.contains(kind) && plain.contains(noise)).then_some(0)
                })
            };
            FoundModels {
                diffusion_model: part("lownoise"),
                high_noise_model: part("highnoise"),
                text_encoder: best_file(&root, &encoders, |name| {
                    (model_file(name) && name.contains("umt5")).then(|| if name.contains("fp16") { 0 } else if name.contains("fp8") { 1 } else { 2 })
                }),
                vae: best_file(&root, &["vae"], |name| (model_file(name) && name.contains("wan_2.1_vae")).then_some(0)),
            }
        }
    }
}

/// The best-ranked file (lowest rank) in the named folders and their subfolders. `rank` gets the lowercase file name.
fn best_file(root: &Path, folders: &[&str], rank: impl Fn(&str) -> Option<u32>) -> Option<String> {
    let mut best: Option<(u32, PathBuf)> = None;
    let mut pending: Vec<(PathBuf, u32)> = folders.iter().map(|folder| (root.join(folder), 0)).collect();
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < 2 {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if let Some(score) = rank(&name) {
                if best.as_ref().is_none_or(|(current, _)| score < *current) {
                    best = Some((score, path));
                }
            }
        }
    }
    best.map(|(_, path)| path.to_string_lossy().into_owned())
}

/// Downloads and unpacks the engine, checking each zip's hash before it is used.
#[tauri::command]
pub async fn local_engine_download(
    app: AppHandle,
    requests: State<'_, AiRequests>,
    request: LocalRequest,
) -> Result<(), String> {
    for zip in &ENGINE_ZIPS {
        validate_engine_url(zip.url)?;
    }
    let engines = engines_dir(&app)?;
    let target = engines.join(ENGINE_BUILD);
    if engine_installed(&target) {
        return Ok(());
    }
    let total: u64 = ENGINE_ZIPS.iter().map(|zip| zip.size).sum();
    requests::run_cancellable(app, &requests, request.request_id, |reporter| async move {
        reporter.progress("downloading", 0.0);
        let client = requests::download_client()?;
        let mut done = 0_u64;
        let mut zips = Vec::new();
        for zip in &ENGINE_ZIPS {
            let path = engines.join(zip.name);
            let complete = std::fs::metadata(&path).map(|meta| meta.len() == zip.size).unwrap_or(false);
            if !complete {
                let download = VerifiedDownload { url: zip.url, size: zip.size, sha256: zip.sha256, what: "engine" };
                download_verified(&client, &reporter, &download, &path, done, total).await?;
            }
            done += zip.size;
            zips.push(path);
        }
        reporter.stage("preparing");
        let unpacked = target.clone();
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(&unpacked);
            for zip in &zips {
                extract_zip(zip, &unpacked)?;
            }
            std::fs::write(unpacked.join(ENGINE_MARKER), json!({ "build": ENGINE_BUILD }).to_string())
                .map_err(|error| format!("Could not finish the engine install: {error}"))?;
            for zip in &zips {
                let _ = std::fs::remove_file(zip);
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| format!("The engine install stopped unexpectedly: {error}"))??;
        reporter.progress("downloading", 1.0);
        Ok(())
    })
    .await
}

fn extract_zip(zip: &Path, target: &Path) -> Result<(), String> {
    let fail = |error: &dyn std::fmt::Display| format!("Could not unpack the engine: {error}");
    let file = std::fs::File::open(zip).map_err(|error| fail(&error))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| fail(&error))?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| fail(&error))?;
        let relative = entry.enclosed_name().ok_or_else(|| fail(&"a file name points outside the folder"))?;
        let path = target.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&path).map_err(|error| fail(&error))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| fail(&error))?;
        }
        let mut output = std::fs::File::create(&path).map_err(|error| fail(&error))?;
        std::io::copy(&mut entry, &mut output).map_err(|error| fail(&error))?;
    }
    Ok(())
}

/// Reads one output stream of the engine so it never blocks, keeping the last lines.
fn pump(mut stream: impl Read + Send + 'static, log: Arc<Mutex<ServerLog>>) {
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        let mut line = Vec::new();
        while let Ok(count) = stream.read(&mut buffer) {
            if count == 0 {
                break;
            }
            for &byte in &buffer[..count] {
                if byte == b'\r' || byte == b'\n' {
                    if !line.is_empty() {
                        log.lock().unwrap_or_else(|error| error.into_inner()).record(&String::from_utf8_lossy(&line));
                        line.clear();
                    }
                } else {
                    line.push(byte);
                }
            }
        }
    });
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|error| format!("Could not find a free port for the local engine: {error}"))
}

/**
 * Starts the engine for a model. Its conditioning cache is off: the cache can
 * hand a later job an earlier prompt's encoding, and after a few images
 * Chroma drew only cartoons and anime, the words of its negative prompt.
 * Encoding each prompt again costs seconds.
 */
fn spawn_server(dir: &Path, model: LocalModel, files: &ModelConfig, idle_minutes: u32) -> Result<Server, String> {
    let port = free_port()?;
    let mut command = Command::new(dir.join(SERVER_EXE));
    command
        .current_dir(dir)
        .args(["--listen-ip", "127.0.0.1", "--listen-port", &port.to_string()])
        .args(["--diffusion-model", &files.diffusion_model])
        .args([model.encoder_flag(), &files.text_encoder])
        .args(["--vae", &files.vae]);
    if model.video() {
        command.args(["--high-noise-diffusion-model", &files.high_noise_model]);
        /*
         * Wan 2.2's two models are larger than the GPU memory together, so the
         * engine keeps part of them outside it. Its default way to apply a LoRA
         * (into the weights, at once) then stops the engine with an error; at
         * run time it works.
         */
        command.args(["--lora-apply-mode", "at_runtime"]);
    }
    command.args(["--conditioning-cache-size", "0"]);
    if let Some(args) = model.model_args() {
        command.args(["--model-args", args]);
    }
    if let Some(shift) = model.flow_shift() {
        command.args(["--flow-shift", &shift.to_string()]);
    }
    if let Some(dir) = files.lora_dir() {
        command.arg("--lora-model-dir").arg(dir);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|error| format!("Could not start the local engine: {error}"))?;
    #[cfg(windows)]
    stop_with_app(&child);
    let log = Arc::new(Mutex::new(ServerLog::default()));
    if let Some(stdout) = child.stdout.take() {
        pump(stdout, log.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, log.clone());
    }
    Ok(Server {
        child,
        port,
        model,
        files: files.clone(),
        idle_minutes,
        ready: false,
        busy: 0,
        last_used: Instant::now(),
        log,
    })
}

/// Puts the engine in a job object that Windows closes with Image Sage, so the engine never outlives the app.
#[cfg(windows)]
fn stop_with_app(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::Win32::{Foundation::HANDLE, System::JobObjects::*};

    static JOB: OnceLock<Option<usize>> = OnceLock::new();
    let job = JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .ok()?;
        Some(job.0 as usize)
    });
    if let Some(job) = job {
        unsafe {
            let _ = AssignProcessToJobObject(HANDLE(*job as *mut _), HANDLE(child.as_raw_handle()));
        }
    }
}

/// While a job uses the engine, the idle check leaves it running.
struct Session {
    engine: LocalEngine,
    port: u16,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(server) = self.engine.lock().as_mut().filter(|server| server.port == self.port) {
            server.busy = server.busy.saturating_sub(1);
            server.last_used = Instant::now();
        }
    }
}

/**
 * Starts the engine with the model's saved files, or reuses it, and waits
 * until the model is loaded. An engine with another model stops first,
 * but not while it has a job; the new job is then refused.
 */
async fn open_session(app: &AppHandle, engine: &LocalEngine, reporter: &ProgressReporter, model: LocalModel) -> Result<Session, String> {
    open_session_with(app, &load_config(app)?, engine, reporter, model).await
}

/// The same as `open_session`, with the given settings in place of the saved ones.
async fn open_session_with(app: &AppHandle, config: &LocalConfig, engine: &LocalEngine, reporter: &ProgressReporter, model: LocalModel) -> Result<Session, String> {
    let dir = engines_dir(app)?.join(ENGINE_BUILD);
    start_session(&dir, config, engine, Some(reporter), model).await
}

/// The same as `open_session`, from the engine's folder and the settings; a request with no window has no reporter.
async fn start_session(
    dir: &Path,
    config: &LocalConfig,
    engine: &LocalEngine,
    reporter: Option<&ProgressReporter>,
    model: LocalModel,
) -> Result<Session, String> {
    if !engine_installed(dir) {
        return Err("The local engine is not installed. Download it in Settings → Local.".into());
    }
    let files = config.model(model);
    let missing = files.missing(model);
    if !missing.is_empty() {
        return Err(format!("Choose the {} {} in Settings → Local.", model.name(), missing.join(", ")));
    }
    let port = {
        let mut slot = engine.lock();
        let reusable = slot.as_mut().is_some_and(|server| {
            server.model == model && same_files(&server.files, &files) && matches!(server.child.try_wait(), Ok(None))
        });
        if !reusable {
            /* A job of another model must not stop the engine under a job that runs, such as a video. */
            if slot.as_mut().is_some_and(|server| server.busy > 0 && matches!(server.child.try_wait(), Ok(None))) {
                return Err("The local engine is busy with another job. Wait until that job is done, or cancel it.".into());
            }
            if let Some(old) = slot.take() {
                old.stop();
            }
            *slot = Some(spawn_server(dir, model, &files, config.idle_minutes)?);
        }
        let server = slot.as_mut().expect("the engine was just started");
        server.busy += 1;
        server.last_used = Instant::now();
        server.port
    };
    let session = Session { engine: engine.clone(), port };
    wait_until_ready(engine, port, reporter).await?;
    Ok(session)
}

async fn wait_until_ready(engine: &LocalEngine, port: u16, reporter: Option<&ProgressReporter>) -> Result<(), String> {
    if engine.lock().as_ref().is_some_and(|server| server.port == port && server.ready) {
        return Ok(());
    }
    if let Some(reporter) = reporter {
        reporter.stage("loading");
    }
    let client = requests::client()?;
    let url = format!("http://127.0.0.1:{port}/sdcpp/v1/capabilities");
    let started = Instant::now();
    loop {
        {
            let mut slot = engine.lock();
            let Some(server) = slot.as_mut().filter(|server| server.port == port) else {
                return Err("The local engine was stopped.".into());
            };
            if let Ok(Some(status)) = server.child.try_wait() {
                let reason = server.log.lock().unwrap_or_else(|error| error.into_inner()).last_error();
                slot.take();
                return Err(match reason {
                    Some(reason) => format!("The local engine stopped ({status}): {reason}"),
                    None => format!("The local engine stopped ({status})."),
                });
            }
        }
        if client.get(&url).send().await.is_ok_and(|response| response.status().is_success()) {
            if let Some(server) = engine.lock().as_mut().filter(|server| server.port == port) {
                server.ready = true;
            }
            return Ok(());
        }
        if started.elapsed() > LOAD_TIMEOUT {
            return Err("The local engine did not load the model in 10 minutes.".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Starts the engine and loads the model, to check the settings.
#[tauri::command]
pub async fn local_load(
    app: AppHandle,
    requests: State<'_, AiRequests>,
    engine: State<'_, LocalEngine>,
    request: LocalLoadRequest,
) -> Result<String, String> {
    let engine = engine.inner().clone();
    let handle = app.clone();
    let model = request.model;
    requests::run_cancellable(app, &requests, request.request_id, move |reporter| async move {
        let started = Instant::now();
        let _session = open_session(&handle, &engine, &reporter, model).await?;
        Ok(format!("The model is loaded and ready ({} s).", started.elapsed().as_secs()))
    })
    .await
}

/**
 * Explains a failed job. When the engine stopped during the job, the reason
 * is the last line it printed, not the lost connection that the job saw.
 */
async fn job_error(engine: &LocalEngine, port: u16, error: String) -> String {
    /* The connection closes a moment before Windows reports that the engine exited. */
    for _ in 0..10 {
        {
            let mut slot = engine.lock();
            let Some(server) = slot.as_mut().filter(|server| server.port == port) else { return error };
            if let Ok(Some(status)) = server.child.try_wait() {
                let reason = server.log.lock().unwrap_or_else(|error| error.into_inner()).last_error();
                slot.take();
                return match reason {
                    Some(reason) => format!("The local engine stopped during the job ({status}): {reason}"),
                    None => format!("The local engine stopped during the job ({status})."),
                };
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    error
}

/// Asks the engine to stop a job when Image Sage stops waiting for it (cancel or error).
struct CancelOnDrop(Option<String>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(url) = self.0.take() {
            tauri::async_runtime::spawn(async move {
                if let Ok(client) = requests::client() {
                    let _ = client.post(url).send().await;
                }
            });
        }
    }
}

fn parse_size(size: &str) -> Result<(u32, u32), String> {
    let invalid = || format!("The image size {size} is not valid for the local engine.");
    let (width, height) = size.split_once('x').ok_or_else(invalid)?;
    let width: u32 = width.parse().map_err(|_| invalid())?;
    let height: u32 = height.parse().map_err(|_| invalid())?;
    let valid = |side: u32| (256..=4096).contains(&side) && side % 16 == 0;
    if valid(width) && valid(height) {
        Ok((width, height))
    } else {
        Err(invalid())
    }
}

/**
 * A new seed for a job. Image Sage picks it, not the engine, so it knows the
 * seed and can use it again. It stays below 2^31 for the engine.
 */
fn random_seed() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    (std::collections::hash_map::RandomState::new().build_hasher().finish() % (1 << 31)) as u32
}

/**
 * The engine's job request: the prompt, the size, the seed, the sampling
 * settings from Settings → Local, and for an edit the image as
 * Qwen-Image-2.1's reference. A new image's prompt starts with the model's
 * prompt start; an edit keeps the image's own style.
 */
#[allow(clippy::too_many_arguments)]
fn generate_body(model: LocalModel, prompt: &str, width: u32, height: u32, steps: u32, files: &ModelConfig, image: Option<&str>, seed: u32) -> Value {
    let sampler = files.sampler.trim();
    let mut sample_params = json!({
        "sample_method": if sampler.is_empty() { "euler" } else { sampler },
        "sample_steps": steps,
        "guidance": { "txt_cfg": model.cfg_scale() }
    });
    if let Some(shift) = model.flow_shift() {
        sample_params["flow_shift"] = json!(shift);
    }
    let scheduler = files.scheduler.trim();
    sample_params["scheduler"] = json!(if scheduler.is_empty() { model.default_scheduler() } else { scheduler });
    let prefix = files.prompt_prefix.as_deref().unwrap_or_default().trim();
    let prompt = if image.is_none() && !prefix.is_empty() { format!("{prefix} {prompt}") } else { prompt.to_string() };
    let mut body = json!({
        "prompt": prompt,
        "negative_prompt": files.negative_prompt.trim(),
        "width": width,
        "height": height,
        "seed": seed,
        "sample_params": sample_params,
        "preview": "proj",
        "preview_interval": 1,
        "output_format": "png"
    });
    if let Some(image) = image {
        body["ref_images"] = json!([image]);
    }
    let loras = files.job_loras();
    if !loras.is_empty() {
        body["lora"] = json!(loras);
    }
    body
}

/**
 * Everything that made a local image, read from the engine's job request so
 * it matches what was sent: the engine build, the model files, the LoRAs and
 * their strengths, the exact prompts, the seed, the sampling settings and
 * the size. The layer keeps it, so the user can inspect it and make the same
 * image again.
 */
fn job_recipe(model: LocalModel, files: &ModelConfig, body: &Value) -> Value {
    let params = &body["sample_params"];
    let lora_dir = files.lora_dir();
    let loras: Vec<Value> = body["lora"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|lora| {
                    let name = lora["path"].as_str().unwrap_or_default();
                    let file = lora_dir.as_ref().map(|dir| dir.join(name).to_string_lossy().into_owned()).unwrap_or_else(|| name.to_string());
                    let mut entry = json!({ "file": file, "strength": lora["multiplier"] });
                    if lora["is_high_noise"] == true {
                        entry["highNoise"] = json!(true);
                    }
                    entry
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "engine": ENGINE_RELEASE,
        "model": model.name(),
        "modelId": model,
        "files": {
            "diffusionModel": files.diffusion_model,
            "textEncoder": files.text_encoder,
            "vae": files.vae
        },
        "loras": loras,
        "prompt": body["prompt"],
        "negativePrompt": body["negative_prompt"],
        "seed": body["seed"],
        "sampler": params["sample_method"],
        "scheduler": params["scheduler"],
        "steps": params["sample_steps"],
        "cfgScale": params["guidance"]["txt_cfg"],
        "flowShift": params.get("flow_shift"),
        "modelArgs": model.model_args(),
        "width": body["width"],
        "height": body["height"],
        "edit": body.get("ref_images").is_some()
    })
}

/// A recipe's CFG scale and flow shift, which Settings → Local does not hold; none is the engine's own shift for the size.
fn apply_recipe_sampling(body: &mut Value, recipe: &JobRecipe) {
    let params = &mut body["sample_params"];
    params["guidance"]["txt_cfg"] = json!(recipe.cfg_scale);
    match recipe.flow_shift {
        Some(shift) => params["flow_shift"] = json!(shift),
        None => {
            if let Some(params) = params.as_object_mut() {
                params.remove("flow_shift");
            }
        }
    }
}

/// Makes a new image from a prompt, or with Qwen-Image-2.1 edits the given image, on this computer.
#[tauri::command]
pub async fn local_generate(
    app: AppHandle,
    requests: State<'_, AiRequests>,
    engine: State<'_, LocalEngine>,
    request: LocalGenerateRequest,
) -> Result<AiImage, String> {
    let (width, height) = parse_size(&request.size)?;
    let model = request.model;
    if model.video() {
        return Err(format!("{} makes video only; it cannot make an image.", model.name()));
    }
    if request.image.is_some() && !model.edits() {
        return Err(format!("{} makes new images only; it cannot edit an image.", model.name()));
    }
    let recipe = request.recipe;
    let steps = recipe.as_ref().map_or_else(|| model.steps(&request.quality), |recipe| recipe.steps);
    let engine = engine.inner().clone();
    let handle = app.clone();
    let prompt = request.prompt;
    let image = request.image;
    let seed = request.seed.unwrap_or_else(random_seed);
    requests::run_cancellable(app, &requests, request.request_id, move |reporter| async move {
        /* Saved settings replace the model's settings for this job only; the engine restarts when their files differ. */
        let mut config = load_config(&handle)?;
        if let Some(recipe) = &recipe {
            let files = recipe_files(&config.model(model), recipe)?;
            config.models.insert(model, files);
        }
        let session = open_session_with(&handle, &config, &engine, &reporter, model).await?;
        let files = config.model(model);
        reporter.progress("generating", 0.0);
        let mut body = generate_body(model, &prompt, width, height, steps, &files, image.as_deref(), seed);
        if let Some(recipe) = &recipe {
            apply_recipe_sampling(&mut body, recipe);
        }
        let made = run_image_job(session.port, &body, |job| {
            if job.step >= job.total {
                reporter.stage("finishing");
            } else {
                reporter.progress("generating", job.step as f64 / job.total as f64);
            }
            if let Some(image) = job.preview.filter(|_| job.step % 5 == 0) {
                reporter.partial(job.step, format!("data:image/png;base64,{image}"));
            }
        })
        .await;
        let image = match made {
            Ok(image) => image,
            Err(error) => return Err(job_error(&engine, session.port, error).await),
        };
        Ok(AiImage { data_url: format!("data:image/png;base64,{image}"), usage: None, seed: Some(seed), recipe: Some(job_recipe(model, &files, &body)) })
    })
    .await
}

fn parse_frames(frames: u32) -> Result<u32, String> {
    if (5..=MAX_VIDEO_FRAMES).contains(&frames) && frames % 4 == 1 {
        Ok(frames)
    } else {
        Err(format!("A clip of {frames} pictures is not valid for Wan 2.2."))
    }
}

/**
 * The engine's job request for one clip. Wan 2.2 samples with two models:
 * the high-noise model starts the clip and the low-noise model finishes it.
 * The engine divides the steps between them at `moe_boundary`. The flow
 * shift and the boundary are the model makers' values: with a first picture
 * (image-to-video) 5 and 0.9, from the prompt alone (text-to-video) 8 and 0.875.
 */
fn video_body(prompt: &str, width: u32, height: u32, frames: u32, files: &ModelConfig, image: Option<&str>) -> Value {
    let (shift, boundary) = if image.is_some() { (5.0, 0.9) } else { (8.0, 0.875) };
    let sample_params = |steps: i64| {
        json!({
            "sample_method": "euler",
            "sample_steps": steps,
            "flow_shift": shift,
            "guidance": { "txt_cfg": LocalModel::WanImage.cfg_scale() }
        })
    };
    let mut body = json!({
        "prompt": prompt,
        "negative_prompt": files.negative_prompt.trim(),
        "width": width,
        "height": height,
        "seed": -1,
        "video_frames": frames,
        "fps": VIDEO_FPS,
        "moe_boundary": boundary,
        "sample_params": sample_params(i64::from(VIDEO_STEPS)),
        /* -1 lets the engine take the high-noise steps from the boundary. */
        "high_noise_sample_params": sample_params(-1),
        "preview": "proj",
        "preview_interval": 1,
        "output_format": "webm"
    });
    if let Some(image) = image {
        body["init_image"] = json!(image);
    }
    let loras = files.job_loras();
    if !loras.is_empty() {
        body["lora"] = json!(loras);
    }
    body
}

/**
 * Makes a short video clip with Wan 2.2 on this computer and keeps it in
 * memory as the app's current clip. The video window then reads it.
 */
#[tauri::command]
pub async fn local_video(
    app: AppHandle,
    requests: State<'_, AiRequests>,
    engine: State<'_, LocalEngine>,
    request: LocalVideoRequest,
) -> Result<LocalClip, String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let (width, height) = parse_size(&request.size)?;
    let frames = parse_frames(request.frames)?;
    let prompt = request.prompt.trim().to_string();
    let model = request.model;
    if !model.video() {
        return Err(format!("{} makes images only; it cannot make a video.", model.name()));
    }
    /* A clip that starts from a picture can have no prompt; the model then chooses the motion. */
    if prompt.is_empty() && !model.starts_from_picture() {
        return Err("Write what happens in the video first.".into());
    }
    let save_to = request.save_to;
    if save_to.as_deref().is_some_and(|path| !crate::video::is_webm_name(path)) {
        return Err("The video file name must end with .webm.".into());
    }
    let image = request.image.filter(|_| model.starts_from_picture());
    if model.starts_from_picture() && image.is_none() {
        return Err("Image-to-video starts from a picture. Right-click a layer in Image Sage and choose Make Video.".into());
    }
    let engine = engine.inner().clone();
    let handle = app.clone();
    requests::run_cancellable(app, &requests, request.request_id, move |reporter| async move {
        let session = open_session(&handle, &engine, &reporter, model).await?;
        let files = load_config(&handle)?.model(model);
        reporter.progress("generating", 0.0);
        let body = video_body(&prompt, width, height, frames, &files, image.as_deref());
        let total = u64::from(VIDEO_STEPS);
        let made = run_job(session.port, JobKind::Video, &body, |job| {
            if job.step >= total {
                reporter.stage("finishing");
            } else {
                reporter.progress("generating", job.step as f64 / total as f64);
            }
            if let Some(image) = job.preview {
                reporter.partial(job.step, format!("data:image/png;base64,{image}"));
            }
        })
        .await;
        let result = match made {
            Ok(result) => result,
            Err(error) => return Err(job_error(&engine, session.port, error).await),
        };
        let encoded = result["b64_json"].as_str().ok_or("The local engine returned no video.")?;
        let bytes = STANDARD.decode(encoded).map_err(|error| format!("The local engine returned a video that is not valid: {error}"))?;
        match save_to {
            Some(path) => std::fs::write(&path, &bytes).map_err(|error| format!("Could not save {path}: {error}"))?,
            None => crate::video::keep_clip(&handle, bytes),
        }
        Ok(LocalClip {
            fps: result["fps"].as_u64().unwrap_or(u64::from(VIDEO_FPS)),
            frame_count: result["frame_count"].as_u64().unwrap_or(u64::from(frames)),
        })
    })
    .await
}

/**
 * A new sampling step of a running job; `preview` is a small PNG of the image
 * so far, as base64. A clip samples in two passes, one for each Wan 2.2
 * model: `step` and `total` count the steps of the passes up to now together.
 */
struct JobStep<'a> {
    step: u64,
    total: u64,
    preview: Option<&'a str>,
}

/// What a job makes; each kind has its own engine route.
#[derive(Clone, Copy)]
enum JobKind {
    Image,
    Video,
}

impl JobKind {
    fn route(self) -> &'static str {
        match self {
            Self::Image => "img_gen",
            Self::Video => "vid_gen",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
        }
    }
}

/// Gives the engine one image job and waits for its image, which it returns as PNG base64.
async fn run_image_job(port: u16, body: &Value, on_step: impl FnMut(JobStep<'_>) + Send) -> Result<String, String> {
    let result = run_job(port, JobKind::Image, body, on_step).await?;
    let image = result["images"][0]["b64_json"].as_str().ok_or("The local engine returned no image.")?;
    Ok(image.to_string())
}

/**
 * Gives the engine one job and waits for its result. It calls `on_step` once
 * for each new sampling step. If the caller stops waiting, the engine is told
 * to cancel the job.
 */
async fn run_job(port: u16, kind: JobKind, body: &Value, mut on_step: impl FnMut(JobStep<'_>) + Send) -> Result<Value, String> {
    let client = requests::client()?;
    let base = format!("http://127.0.0.1:{port}/sdcpp/v1");
    let fail = |error: reqwest::Error| requests::describe_transport_error("the local engine", &error);
    let created: Value = client.post(format!("{base}/{}", kind.route())).json(body).send().await.map_err(fail)?.json().await.map_err(fail)?;
    let id = created["id"]
        .as_str()
        .ok_or_else(|| format!("The local engine did not accept the job: {created}"))?
        .to_string();
    let mut cancel = CancelOnDrop(Some(format!("{base}/jobs/{id}/cancel")));
    let mut passes = PassSteps::default();
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        let mut job: Value = client.get(format!("{base}/jobs/{id}")).send().await.map_err(fail)?.json().await.map_err(fail)?;
        match job["status"].as_str() {
            Some("completed") => {
                cancel.0 = None;
                return Ok(job["result"].take());
            }
            Some("failed") | Some("cancelled") => {
                cancel.0 = None;
                let reason = job["error"]["message"].as_str().unwrap_or("no reason given");
                return Err(format!("The local engine could not make the {}: {reason}", kind.name()));
            }
            _ => {
                let preview = &job["preview"];
                let (Some(step), Some(total)) = (preview["step"].as_u64(), preview["total_steps"].as_u64()) else { continue };
                let Some((step, total)) = passes.next(preview["pass"].as_u64().unwrap_or(1), step, total) else { continue };
                on_step(JobStep { step, total, preview: preview["b64_json"].as_str() });
            }
        }
    }
}

/**
 * Joins a job's sampling passes into one count. The engine restarts `step`
 * at 1 in each pass; this adds the steps of the passes before.
 */
#[derive(Default)]
struct PassSteps {
    pass: u64,
    step: u64,
    /// The steps of the passes before this one.
    before: u64,
    /// The steps of this pass.
    total: u64,
}

impl PassSteps {
    /// The step and total over all passes up to now, or none when the engine shows the same step again.
    fn next(&mut self, pass: u64, step: u64, total: u64) -> Option<(u64, u64)> {
        if total == 0 || (pass == self.pass && step == self.step) {
            return None;
        }
        if pass != self.pass {
            self.before += self.total;
            self.pass = pass;
        }
        self.step = step;
        self.total = total;
        Some((self.before + step, self.before + total))
    }
}

/// How many images one request file can ask for.
const MAX_REQUEST_IMAGES: u32 = 50;

/**
 * A request from another program, such as Chat Sage, read from a JSON file.
 * Image Sage makes the images with no window and saves them as PNG files.
 */
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileRequest {
    prompt: String,
    /// The folder for the PNG files, as a full path; it is created if it does not exist.
    output_folder: String,
    /// How many images to make; 1 when it is not given.
    count: Option<u32>,
    /// Width and height, such as `1024x1024`; that size when it is not given.
    size: Option<String>,
    /// `low`, `medium`, or `high`; `medium` when it is not given.
    quality: Option<String>,
    /// Chroma1-HD when it is not given.
    model: Option<LocalModel>,
    /// The seed of the first image; the next images use the seeds after it. Random when it is not given.
    seed: Option<u64>,
}

/// A request file's contents after the checks.
#[derive(Debug, PartialEq)]
struct FilePlan {
    prompt: String,
    output_folder: PathBuf,
    count: u32,
    width: u32,
    height: u32,
    steps: u32,
    model: LocalModel,
    seed: Option<u32>,
}

/** The engine takes seeds below 2^31. */
const SEED_LIMIT: u64 = 1 << 31;

/** The seed of image `number` (from 1): the first seed, then each next one, or a random seed. */
fn image_seed(first: Option<u32>, number: u32) -> u32 {
    match first {
        Some(seed) => ((u64::from(seed) + u64::from(number) - 1) % SEED_LIMIT) as u32,
        None => random_seed(),
    }
}

fn plan_file_request(text: &str) -> Result<FilePlan, String> {
    let request: FileRequest = serde_json::from_str(text).map_err(|error| format!("The request file is not valid: {error}"))?;
    let prompt = request.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err("The request has no prompt.".into());
    }
    let output_folder = PathBuf::from(request.output_folder.trim());
    if !output_folder.is_absolute() {
        return Err("The output folder must be a full path.".into());
    }
    let count = request.count.unwrap_or(1);
    if !(1..=MAX_REQUEST_IMAGES).contains(&count) {
        return Err(format!("One request can make 1 to {MAX_REQUEST_IMAGES} images."));
    }
    let quality = request.quality.as_deref().unwrap_or("medium");
    if !matches!(quality, "low" | "medium" | "high") {
        return Err(format!("The quality {quality} is not valid. Use low, medium, or high."));
    }
    let (width, height) = parse_size(request.size.as_deref().unwrap_or("1024x1024"))?;
    let model = request.model.unwrap_or(LocalModel::Chroma);
    if model.video() {
        return Err(format!("{} makes video only. Use chroma1-hd, krea2-noct, qwen-image-2.1, or z-image-turbo.", model.name()));
    }
    let seed = match request.seed {
        Some(seed) if seed >= SEED_LIMIT => return Err(format!("The seed {seed} is too large. Use a number from 0 to {}.", SEED_LIMIT - 1)),
        seed => seed.map(|seed| seed as u32),
    };
    Ok(FilePlan { prompt, output_folder, count, width, height, steps: model.steps(quality), model, seed })
}

/// The app's identifier, which names its data folders. It comes from the Tauri settings file at build time.
fn app_identifier() -> Result<String, String> {
    let settings: Value = serde_json::from_str(include_str!("../tauri.conf.json")).map_err(|error| format!("Could not read the app settings: {error}"))?;
    settings["identifier"].as_str().map(str::to_string).ok_or_else(|| "The app settings have no identifier.".to_string())
}

/**
 * The engines folder and the settings file, in the same places as
 * `engines_dir` and `config_path`. A request with no window has no app
 * handle to ask, so this builds the paths the way Tauri does on Windows.
 */
fn windowless_paths() -> Result<(PathBuf, PathBuf), String> {
    let identifier = app_identifier()?;
    let folder = |variable: &str| {
        std::env::var_os(variable)
            .map(PathBuf::from)
            .ok_or_else(|| format!("Could not find the app data folder ({variable} is not set)."))
    };
    let engines = folder("LOCALAPPDATA")?.join(&identifier).join("engines");
    let settings = folder("APPDATA")?.join(&identifier).join("local-engine.json");
    Ok((engines, settings))
}

/**
 * True when an engine process already runs, most likely for the Image Sage
 * window. Two loaded models do not fit in the GPU memory together, so a
 * request with no window must not start a second engine.
 */
fn engine_process_runs() -> bool {
    let mut command = Command::new("tasklist");
    command.args(["/FI", &format!("IMAGENAME eq {SERVER_EXE}"), "/NH", "/FO", "CSV"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).to_ascii_lowercase().contains(SERVER_EXE))
}

/// Writes one line of JSON for the program that started Image Sage. With no such program, the line goes nowhere.
fn tell(event: Value) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

/**
 * Makes the images of a request file with no window, for another program.
 * Progress and the result go to standard output, one JSON object on each
 * line: `loading`, `progress`, `image` (with the file's path), then `done`
 * (with all paths) or `error` (with a message). Returns the exit code: 0
 * when every image was made.
 */
pub fn run_file_request(path: &str) -> i32 {
    match tauri::async_runtime::block_on(make_request_images(path)) {
        Ok(paths) => {
            tell(json!({ "event": "done", "paths": paths }));
            0
        }
        Err(message) => {
            tell(json!({ "event": "error", "message": message }));
            1
        }
    }
}

async fn make_request_images(path: &str) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("Could not read the request file {path}: {error}"))?;
    let plan = plan_file_request(&text)?;
    if engine_process_runs() {
        return Err("Image Sage's local engine already runs, most likely for the Image Sage window. \
                    Close Image Sage, or wait until its engine stops, then try again."
            .into());
    }
    let (engines, settings) = windowless_paths()?;
    let config = std::fs::read_to_string(settings).map(|text| parse_config(&text)).unwrap_or_default();
    std::fs::create_dir_all(&plan.output_folder).map_err(|error| format!("Could not create the output folder: {error}"))?;
    let engine = LocalEngine::default();
    let result = make_plan_images(&plan, &engines.join(ENGINE_BUILD), &config, &engine).await;
    if let Some(server) = engine.lock().take() {
        server.stop();
    }
    result
}

async fn make_plan_images(plan: &FilePlan, dir: &Path, config: &LocalConfig, engine: &LocalEngine) -> Result<Vec<String>, String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    tell(json!({ "event": "loading" }));
    ECHO_ENGINE.store(true, std::sync::atomic::Ordering::SeqCst);
    let session = start_session(dir, config, engine, None, plan.model).await;
    ECHO_ENGINE.store(false, std::sync::atomic::Ordering::SeqCst);
    let session = session?;
    tell(json!({ "event": "ready" }));
    let files = config.model(plan.model);
    /* The time in the names keeps the files of two requests apart. */
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut paths = Vec::new();
    for number in 1..=plan.count {
        let seed = image_seed(plan.seed, number);
        let body = generate_body(plan.model, &plan.prompt, plan.width, plan.height, plan.steps, &files, None, seed);
        let image = run_image_job(session.port, &body, |job| {
            tell(json!({ "event": "progress", "image": number, "count": plan.count, "step": job.step, "steps": job.total }));
        })
        .await?;
        let bytes = STANDARD.decode(image).map_err(|error| format!("The local engine returned an image that is not valid: {error}"))?;
        let file = plan.output_folder.join(format!("imagesage-{stamp}-{number}.png"));
        std::fs::write(&file, bytes).map_err(|error| format!("Could not save {}: {error}", file.display()))?;
        let file = file.to_string_lossy().into_owned();
        tell(json!({ "event": "image", "image": number, "count": plan.count, "path": file, "seed": seed }));
        paths.push(file);
    }
    Ok(paths)
}

/// Stops the engine after its idle minutes, to free the GPU memory, and forgets an engine that exited.
pub fn watch_idle(engine: LocalEngine) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(IDLE_CHECK).await;
            let mut slot = engine.lock();
            let done = slot.as_mut().is_some_and(|server| {
                let idle = Duration::from_secs(u64::from(server.idle_minutes.max(1)) * 60);
                let exited = !matches!(server.child.try_wait(), Ok(None));
                exited || (server.busy == 0 && server.last_used.elapsed() >= idle)
            });
            if done {
                if let Some(server) = slot.take() {
                    server.stop();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_urls_are_official_and_hashed() {
        for zip in &ENGINE_ZIPS {
            assert!(validate_engine_url(zip.url).is_ok(), "{}", zip.url);
            assert!(zip.url.ends_with(zip.name));
            assert_eq!(zip.sha256.len(), 64);
        }
        assert!(validate_engine_url("https://github.com/leejet/stable-diffusion.cpp.evil/releases/download/master-1/x.zip").is_err());
        assert!(validate_engine_url("https://github.com/leejet/stable-diffusion.cpp/releases/download/master-1/x.exe").is_err());
    }

    #[test]
    fn a_request_file_gets_defaults() {
        let plan = plan_file_request(r#"{"prompt":" a red barn ","outputFolder":"C:\\Images\\Chat"}"#).unwrap();
        assert_eq!(
            plan,
            FilePlan {
                prompt: "a red barn".into(),
                output_folder: PathBuf::from(r"C:\Images\Chat"),
                count: 1,
                width: 1024,
                height: 1024,
                steps: 30,
                model: LocalModel::Chroma,
                seed: None,
            }
        );
    }

    #[test]
    fn a_request_file_seed_counts_up_for_each_image() {
        let plan = plan_file_request(r#"{"prompt":"x","outputFolder":"C:\\Out","count":3,"seed":42}"#).unwrap();
        assert_eq!(plan.seed, Some(42));
        assert_eq!([1, 2, 3].map(|number| image_seed(plan.seed, number)), [42, 43, 44]);
        /** The seeds wrap below the engine's limit. */
        assert_eq!(image_seed(Some((SEED_LIMIT - 1) as u32), 2), 0);
        assert!(plan_file_request(r#"{"prompt":"x","outputFolder":"C:\\Out","seed":2147483648}"#).is_err());
        assert!(plan_file_request(r#"{"prompt":"x","outputFolder":"C:\\Out","seed":-1}"#).is_err());
    }

    #[test]
    fn a_request_file_sets_count_size_quality_and_model() {
        let text = r#"{"prompt":"x","outputFolder":"C:\\Out","count":4,"size":"1280x720","quality":"high","model":"qwen-image-2.1"}"#;
        let plan = plan_file_request(text).unwrap();
        assert_eq!((plan.count, plan.width, plan.height, plan.steps, plan.model), (4, 1280, 720, 35, LocalModel::Qwen));
    }

    #[test]
    fn a_bad_request_file_is_refused() {
        let refused = |text: &str| plan_file_request(text).is_err();
        assert!(refused("not json"));
        assert!(refused(r#"{"outputFolder":"C:\\Out"}"#));
        assert!(refused(r#"{"prompt":"  ","outputFolder":"C:\\Out"}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"Out"}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"C:\\Out","count":0}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"C:\\Out","count":51}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"C:\\Out","size":"1000x1000"}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"C:\\Out","quality":"best"}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"C:\\Out","model":"dall-e"}"#));
        assert!(refused(r#"{"prompt":"x","outputFolder":"C:\\Out","model":"wan-2.2-t2v"}"#));
    }

    #[test]
    fn windowless_paths_use_the_app_identifier() {
        assert_eq!(app_identifier().unwrap(), "com.robmirabelle.imagesage");
        let (engines, settings) = windowless_paths().unwrap();
        assert!(engines.ends_with(r"com.robmirabelle.imagesage\engines"));
        assert!(settings.ends_with(r"com.robmirabelle.imagesage\local-engine.json"));
    }

    #[test]
    fn sizes_must_be_multiples_of_16() {
        assert_eq!(parse_size("1024x768"), Ok((1024, 768)));
        assert!(parse_size("1000x768").is_err());
        assert!(parse_size("128x128").is_err());
        assert!(parse_size("1024").is_err());
    }

    #[test]
    fn quality_sets_the_steps() {
        assert_eq!(LocalModel::Chroma.steps("low"), 20);
        assert_eq!(LocalModel::Chroma.steps("medium"), 30);
        assert_eq!(LocalModel::Chroma.steps("high"), 40);
        assert_eq!(LocalModel::Qwen.steps("low"), 16);
        assert_eq!(LocalModel::Qwen.steps("medium"), 25);
        assert_eq!(LocalModel::Qwen.steps("high"), 35);
        assert_eq!(LocalModel::ZImage.steps("low"), 6);
        assert_eq!(LocalModel::ZImage.steps("medium"), 8);
        assert_eq!(LocalModel::ZImage.steps("high"), 12);
        assert_eq!(LocalModel::Krea2.steps("low"), 6);
        assert_eq!(LocalModel::Krea2.steps("medium"), 8);
        assert_eq!(LocalModel::Krea2.steps("high"), 12);
        assert_eq!(LocalModel::Krea2.cfg_scale(), 1.0);
        assert_eq!(LocalModel::Krea2.default_scheduler(), "discrete");
        assert_eq!(LocalModel::Krea2.encoder_flag(), "--llm");
        assert!(!LocalModel::Krea2.edits());
        assert_eq!(LocalModel::Krea2.default_negative_prompt(), "");
    }

    #[test]
    fn log_keeps_errors_and_skips_progress_bars() {
        let mut log = ServerLog::default();
        log.record("[I] loading diffusion model");
        log.record("  |=====>      | 3/30 - 1.2s/it\u{1b}[K");
        log.record("[E] failed to load model");
        log.record("[I] exiting");
        assert_eq!(log.0.len(), 3);
        assert_eq!(log.last_error().as_deref(), Some("[E] failed to load model"));
    }

    #[test]
    fn config_lists_missing_files_and_defaults_idle_minutes() {
        let config = parse_config(r#"{"models":{"chroma1-hd":{"vae":"C:\\nope\\ae.safetensors"}}}"#);
        assert_eq!(config.idle_minutes, 10);
        let chroma = config.model(LocalModel::Chroma);
        assert_eq!(chroma.negative_prompt, DEFAULT_NEGATIVE_PROMPT);
        assert_eq!(chroma.sampler, "euler");
        assert_eq!(chroma.prompt_prefix.as_deref(), Some("A photo."));
        assert_eq!(config.model(LocalModel::Qwen).prompt_prefix.as_deref(), Some(""));
        assert_eq!(chroma.missing(LocalModel::Chroma), vec!["diffusion model", "text encoder", "VAE"]);
        let qwen = config.model(LocalModel::Qwen);
        assert_eq!(qwen.scheduler, "simple");
        assert_eq!(qwen.missing(LocalModel::Qwen), vec!["diffusion model", "text encoder", "VAE"]);
        let wan = config.model(LocalModel::WanImage);
        assert_eq!(wan.negative_prompt, DEFAULT_VIDEO_NEGATIVE_PROMPT);
        assert_eq!(wan.missing(LocalModel::WanImage), vec!["low-noise model", "high-noise model", "text encoder", "VAE"]);
    }

    #[test]
    fn the_one_lora_of_older_settings_goes_to_the_library_and_stays_chosen() {
        let saved = parse_config(r#"{"models":{"chroma1-hd":{"lora":"D:\\loras\\Photo.safetensors","loraStrength":0.6},"wan-2.2-i2v":{"highNoiseLora":"D:\\loras\\Motion.safetensors","highNoiseLoraStrength":1.0}}}"#);
        let chroma = saved.model(LocalModel::Chroma);
        let photo = LoraChoice { file: "D:\\loras\\Photo.safetensors".into(), strength: 0.6, high_noise: false };
        assert_eq!(chroma.lora, "");
        assert_eq!(chroma.loras, vec![photo.clone()]);
        assert_eq!(chroma.chosen_loras, vec![photo]);
        let wan = saved.model(LocalModel::WanImage);
        assert_eq!(wan.lora, "");
        assert_eq!(wan.chosen_loras, vec![LoraChoice { file: "D:\\loras\\Motion.safetensors".into(), strength: 1.0, high_noise: true }]);
    }

    #[test]
    fn a_lora_header_names_its_base_model() {
        let header = |metadata: Value| json!({ "__metadata__": metadata, "lora.weight": { "dtype": "F16", "shape": [4, 4], "data_offsets": [0, 32] } }).to_string();
        assert_eq!(header_base_model(&header(json!({ "modelspec.architecture": "flux-1-dev/lora", "ss_base_model_version": "flux1" }))).as_deref(), Some("flux-1-dev"));
        assert_eq!(header_base_model(&header(json!({ "ss_base_model_version": "sdxl_base_v1-0" }))).as_deref(), Some("sdxl_base_v1-0"));
        assert_eq!(header_base_model(&header(json!({ "ss_sd_model_name": "D:\\models\\Chroma1-HD.safetensors" }))).as_deref(), Some("Chroma1-HD"));
        assert_eq!(header_base_model(&header(json!({ "ss_base_model_version": "None", "ss_network_dim": "16" }))), None);
        assert_eq!(header_base_model(r#"{"lora.weight":{"dtype":"F16","shape":[4,4],"data_offsets":[0,32]}}"#), None);
        assert_eq!(header_base_model("not json"), None);

        let path = std::env::temp_dir().join(format!("imagesage-lora-{}.safetensors", std::process::id()));
        let text = header(json!({ "modelspec.architecture": "qwen-image/lora" }));
        std::fs::write(&path, [&(text.len() as u64).to_le_bytes()[..], text.as_bytes(), &[0u8; 32]].concat()).unwrap();
        assert_eq!(lora_base_model(&path.to_string_lossy()).as_deref(), Some("qwen-image"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_job_uses_the_chosen_loras_of_the_library() {
        let lora = |name: &str, strength: f64| LoraChoice { file: format!("D:\\models\\loras\\{name}"), strength, high_noise: false };
        let mut files = ModelConfig {
            loras: vec![lora("Photo.safetensors", 0.75), lora("style\\Film.safetensors", 1.0), lora("Unused.safetensors", 1.0)],
            chosen_loras: vec![lora("Photo.safetensors", 0.5), lora("style\\Film.safetensors", 0.9), lora("Removed.safetensors", 1.0)],
            ..ModelConfig::defaults(LocalModel::Chroma)
        };
        files.tidy_loras(LocalModel::Chroma);
        assert_eq!(files.chosen_loras.len(), 2);
        assert_eq!(files.lora_dir(), Some(PathBuf::from("D:\\models\\loras")));
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7);
        assert_eq!(body["lora"], json!([{ "path": "Photo.safetensors", "multiplier": 0.5 }, { "path": "style/Film.safetensors", "multiplier": 0.9 }]));
        let recipe = job_recipe(LocalModel::Chroma, &files, &body);
        assert_eq!(recipe["loras"].as_array().map(Vec::len), Some(2));
        /* Another choice keeps the LoRA folder, so the engine does not restart. */
        let none = ModelConfig { chosen_loras: Vec::new(), ..files.clone() };
        assert!(same_files(&files, &none));
        assert!(generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &none, None, 7).get("lora").is_none());
    }

    #[test]
    fn a_model_from_a_newer_version_does_not_lose_the_other_settings() {
        let saved = parse_config(r#"{"idleMinutes":7,"models":{"chroma1-hd":{"vae":"C:\\ae.safetensors"},"some-later-model":{"vae":"C:\\x.safetensors"}}}"#);
        assert_eq!(saved.idle_minutes, 7);
        assert_eq!(saved.model(LocalModel::Chroma).vae, "C:\\ae.safetensors");
    }

    #[test]
    fn old_settings_become_chromas() {
        let old = parse_config(&json!({ "diffusionModel": "C:\\c.safetensors", "idleMinutes": 5, "negativePrompt": OLD_DEFAULT_NEGATIVE_PROMPT, "scheduler": "" }).to_string());
        assert_eq!(old.idle_minutes, 5);
        let chroma = old.model(LocalModel::Chroma);
        assert_eq!(chroma.diffusion_model, "C:\\c.safetensors");
        assert_eq!(chroma.negative_prompt, DEFAULT_NEGATIVE_PROMPT);
        assert_eq!(chroma.scheduler, "beta");
        assert_eq!(old.model(LocalModel::Qwen), ModelConfig::defaults(LocalModel::Qwen));
        let own = parse_config(r#"{"negativePrompt":"text"}"#);
        assert_eq!(own.model(LocalModel::Chroma).negative_prompt, "text");
        assert_eq!(parse_config("not json"), LocalConfig::default());
    }

    #[test]
    fn job_request_has_the_sampling_settings() {
        let mut files = ModelConfig { sampler: "dpm++2m".into(), ..ModelConfig::defaults(LocalModel::Chroma) };
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7);
        assert_eq!(body["seed"], 7);
        assert_eq!(body["negative_prompt"], DEFAULT_NEGATIVE_PROMPT);
        assert_eq!(body["prompt"], "A photo. a cat");
        assert_eq!(body["sample_params"]["sample_method"], "dpm++2m");
        assert_eq!(body["sample_params"]["scheduler"], "beta");
        assert_eq!(body["sample_params"]["flow_shift"], 1.0);
        assert_eq!(body["sample_params"]["guidance"]["txt_cfg"], 3.5);
        assert!(body.get("ref_images").is_none());
        files.scheduler = "karras".into();
        files.sampler = " ".into();
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7);
        assert_eq!(body["sample_params"]["scheduler"], "karras");
        assert_eq!(body["sample_params"]["sample_method"], "euler");
        files.scheduler = String::new();
        files.prompt_prefix = Some(" ".into());
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7);
        assert_eq!(body["sample_params"]["scheduler"], "beta");
        assert_eq!(body["prompt"], "a cat");
    }

    #[test]
    fn recipe_matches_the_job_request() {
        let files = ModelConfig { lora: "D:\\models\\loras\\FineArtPhoto2.safetensors".into(), ..ModelConfig::defaults(LocalModel::Chroma) };
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7);
        let recipe = job_recipe(LocalModel::Chroma, &files, &body);
        assert_eq!(recipe["seed"], 7);
        assert_eq!(recipe["prompt"], "A photo. a cat");
        assert_eq!(recipe["negativePrompt"], DEFAULT_NEGATIVE_PROMPT);
        assert_eq!(recipe["sampler"], body["sample_params"]["sample_method"]);
        assert_eq!(recipe["scheduler"], "beta");
        assert_eq!(recipe["steps"], 30);
        assert_eq!(recipe["cfgScale"], 3.5);
        assert_eq!(recipe["flowShift"], 1.0);
        assert_eq!(recipe["width"], 1024);
        assert_eq!(recipe["edit"], false);
        assert_eq!(recipe["loras"], json!([{ "file": "D:\\models\\loras\\FineArtPhoto2.safetensors", "strength": 0.75 }]));
        assert!(ENGINE_ZIPS.iter().all(|zip| zip.url.contains(ENGINE_RELEASE.trim_start_matches("stable-diffusion.cpp "))));
    }

    #[test]
    fn a_recipe_makes_the_same_job_again() {
        let dir = std::env::temp_dir().join(format!("imagesage-recipe-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("loras")).unwrap();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, b"x").unwrap();
            path.to_string_lossy().into_owned()
        };
        let files = ModelConfig {
            diffusion_model: file("chroma.gguf"),
            text_encoder: file("t5.gguf"),
            vae: file("ae.safetensors"),
            lora: file("loras/style.safetensors"),
            sampler: "dpm++2m".into(),
            ..ModelConfig::defaults(LocalModel::Chroma)
        };
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 42);
        let saved = job_recipe(LocalModel::Chroma, &files, &body);
        assert_eq!(saved["modelId"], "chroma1-hd");
        let recipe: JobRecipe = serde_json::from_value(saved.clone()).unwrap();
        let again = recipe_files(&ModelConfig::defaults(LocalModel::Chroma), &recipe).unwrap();
        let mut body_again = generate_body(LocalModel::Chroma, saved["prompt"].as_str().unwrap(), 1024, 768, recipe.steps, &again, None, 42);
        apply_recipe_sampling(&mut body_again, &recipe);
        assert_eq!(body_again, body);
        let missing = JobRecipe { files: RecipeFiles { vae: dir.join("gone.safetensors").to_string_lossy().into_owned(), ..recipe.files }, ..recipe };
        assert!(recipe_files(&files, &missing).unwrap_err().contains("gone.safetensors"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lora_goes_by_name_from_its_folder() {
        let mut files = ModelConfig::defaults(LocalModel::Chroma);
        assert!(files.lora_dir().is_none());
        assert!(generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7).get("lora").is_none());
        files.lora = "D:\\models\\loras\\FineArtPhoto2.safetensors".into();
        assert_eq!(files.lora_dir(), Some(PathBuf::from("D:\\models\\loras")));
        assert_eq!(files.lora_name(&files.lora).as_deref(), Some("FineArtPhoto2.safetensors"));
        let body = generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7);
        assert_eq!(body["lora"], json!([{ "path": "FineArtPhoto2.safetensors", "multiplier": 0.75 }]));
        assert!(files.missing(LocalModel::Chroma).contains(&"LoRA"));
        files.lora_strength = 0.0;
        assert!(generate_body(LocalModel::Chroma, "a cat", 1024, 768, 30, &files, None, 7).get("lora").is_none());
        let other_strength = ModelConfig { lora_strength: 1.0, ..files.clone() };
        assert!(same_files(&files, &other_strength));
        let other_folder = ModelConfig { lora: "E:\\loras\\FineArtPhoto2.safetensors".into(), ..files.clone() };
        assert!(!same_files(&files, &other_folder));
        let saved = parse_config(r#"{"models":{"chroma1-hd":{"sampler":"euler"}}}"#);
        assert_eq!(saved.model(LocalModel::Chroma).lora, "");
        assert_eq!(saved.model(LocalModel::Chroma).lora_strength, 0.75);
    }

    #[test]
    fn qwen_edit_sends_the_image_and_keeps_the_engine_shift() {
        let files = ModelConfig { prompt_prefix: Some("A photo.".into()), ..ModelConfig::defaults(LocalModel::Qwen) };
        let body = generate_body(LocalModel::Qwen, "make it night", 1024, 768, 25, &files, Some("data:image/png;base64,AAAA"), 7);
        assert_eq!(body["prompt"], "make it night");
        assert_eq!(body["ref_images"], json!(["data:image/png;base64,AAAA"]));
        assert!(body["sample_params"].get("flow_shift").is_none());
        assert_eq!(body["sample_params"]["scheduler"], "simple");
        assert_eq!(body["sample_params"]["guidance"]["txt_cfg"], 3.0);
    }

    #[test]
    fn a_clip_job_uses_both_wan_models() {
        let files = ModelConfig::defaults(LocalModel::WanText);
        let body = video_body("a fox runs", 832, 480, 81, &files, None);
        assert_eq!(body["video_frames"], 81);
        assert_eq!(body["fps"], 16);
        assert_eq!(body["moe_boundary"], 0.875);
        assert_eq!(body["sample_params"]["sample_steps"], 20);
        assert_eq!(body["sample_params"]["flow_shift"], 8.0);
        assert_eq!(body["high_noise_sample_params"]["sample_steps"], -1);
        assert_eq!(body["negative_prompt"], DEFAULT_VIDEO_NEGATIVE_PROMPT);
        assert_eq!(body["output_format"], "webm");
        assert!(body.get("init_image").is_none());
        let body = video_body("a fox runs", 832, 480, 33, &files, Some("data:image/png;base64,AAAA"));
        assert_eq!(body["init_image"], "data:image/png;base64,AAAA");
        assert_eq!(body["moe_boundary"], 0.9);
        assert_eq!(body["sample_params"]["flow_shift"], 5.0);
    }

    #[test]
    fn a_clip_job_has_a_lora_for_each_wan_model() {
        let mut files = ModelConfig::defaults(LocalModel::WanImage);
        assert!(video_body("a fox runs", 832, 480, 81, &files, None).get("lora").is_none());
        files.lora = "D:\\models\\loras\\Motion_Low.safetensors".into();
        files.high_noise_lora = "D:\\models\\loras\\Motion_High.safetensors".into();
        files.high_noise_lora_strength = 0.8;
        assert_eq!(files.lora_dir(), Some(PathBuf::from("D:\\models\\loras")));
        let body = video_body("a fox runs", 832, 480, 81, &files, None);
        assert_eq!(
            body["lora"],
            json!([
                { "path": "Motion_Low.safetensors", "multiplier": 1.0 },
                { "path": "Motion_High.safetensors", "multiplier": 0.8, "is_high_noise": true }
            ])
        );
        assert_eq!(files.missing(LocalModel::WanImage)[4..], ["LoRA"]);
        /* LoRAs in two folders: the engine reads them from the nearest folder that holds both. */
        files.high_noise_lora = "D:\\models\\loras\\wan\\Motion_High.safetensors".into();
        assert_eq!(files.lora_dir(), Some(PathBuf::from("D:\\models\\loras")));
        assert_eq!(files.lora_name(&files.high_noise_lora).as_deref(), Some("wan/Motion_High.safetensors"));
        /* Only the high-noise LoRA, at strength 0 for the other: one entry. */
        files.lora = String::new();
        let body = video_body("a fox runs", 832, 480, 81, &files, None);
        assert_eq!(body["lora"], json!([{ "path": "Motion_High.safetensors", "multiplier": 0.8, "is_high_noise": true }]));
    }

    #[test]
    fn clip_lengths_are_a_multiple_of_4_plus_1() {
        assert_eq!(parse_frames(33), Ok(33));
        assert_eq!(parse_frames(81), Ok(81));
        assert!(parse_frames(32).is_err());
        assert!(parse_frames(1).is_err());
        assert!(parse_frames(85).is_err());
    }

    #[test]
    fn one_saved_wan_entry_goes_to_its_kind() {
        let saved = |name: &str| json!({ "models": { "wan-2.2": { "diffusionModel": format!("D:\\models\\{name}"), "lora": "D:\\loras\\a.safetensors" } } }).to_string();
        let config = parse_config(&saved("wan2.2_t2v_low_noise_14B_fp8_scaled.safetensors"));
        assert!(config.model(LocalModel::WanText).diffusion_model.ends_with("wan2.2_t2v_low_noise_14B_fp8_scaled.safetensors"));
        assert_eq!(config.model(LocalModel::WanText).chosen_loras[0].file, "D:\\loras\\a.safetensors");
        assert_eq!(config.model(LocalModel::WanImage), ModelConfig::defaults(LocalModel::WanImage));
        let config = parse_config(&saved("wan2.2_i2v_low_noise_14B_fp8_scaled.safetensors"));
        assert!(config.model(LocalModel::WanImage).diffusion_model.ends_with("wan2.2_i2v_low_noise_14B_fp8_scaled.safetensors"));
        assert_eq!(config.model(LocalModel::WanText), ModelConfig::defaults(LocalModel::WanText));
        assert!(LocalModel::WanImage.starts_from_picture());
        assert!(!LocalModel::WanText.starts_from_picture());
    }

    #[test]
    fn steps_of_two_passes_count_as_one() {
        let mut passes = PassSteps::default();
        assert_eq!(passes.next(1, 1, 10), Some((1, 10)));
        assert_eq!(passes.next(1, 1, 10), None);
        assert_eq!(passes.next(1, 10, 10), Some((10, 10)));
        assert_eq!(passes.next(2, 1, 10), Some((11, 20)));
        assert_eq!(passes.next(2, 10, 10), Some((20, 20)));
        assert_eq!(passes.next(2, 10, 0), None);
    }

    #[test]
    fn finds_comfyui_models_from_the_root_folder() {
        let root = std::env::temp_dir().join(format!("imagesage-find-{}", std::process::id()));
        let models = root.join("ComfyUI").join("models");
        for (folder, name) in [
            ("diffusion_models", "Chroma1-Base.safetensors"),
            ("diffusion_models", "Chroma1-HD.safetensors"),
            ("diffusion_models", "wan2.2_t2v_low_noise_14B_fp8_scaled.safetensors"),
            ("diffusion_models", "wan2.2_t2v_high_noise_14B_fp8_scaled.safetensors"),
            ("diffusion_models", "Wan2.2-I2V-A14B-LowNoise-Q8_0.gguf"),
            ("text_encoders", "umt5_xxl_fp8_e4m3fn_scaled.safetensors"),
            ("text_encoders", "t5xxl_fp8_e4m3fn.safetensors"),
            ("text_encoders", "t5xxl_fp16.safetensors"),
            ("vae", "ae.safetensors"),
            ("vae/Wan", "wan_2.1_vae.safetensors"),
            ("diffusion_models", "qwen_image_2.1_turbo_int8_convrot.safetensors"),
            ("diffusion_models", "qwen_image_2.1_int8_convrot.safetensors"),
            ("diffusion_models", "KreaNoct_V4_int8_convrot.safetensors"),
            ("text_encoders", "qwen3vl_4b_fp8_scaled.safetensors"),
            ("vae", "qwen_image_vae.safetensors"),
            ("diffusion_models", "NoctQ_V4_int8_convrot.safetensors"),
            ("text_encoders", "qwen3vl_8b_bf16.safetensors"),
            ("text_encoders", "qwen3vl_8b_int8_convrot.safetensors"),
            ("vae", "qwen_image_2.1_vae_bf16.safetensors"),
            ("diffusion_models", "z_image_bf16.safetensors"),
            ("diffusion_models", "z_image_turbo_bf16.safetensors"),
            ("text_encoders", "qwen_3_4b.safetensors"),
        ] {
            let dir = models.join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let found = find_models(&root, LocalModel::Chroma);
        let name = |path: &Option<String>| path.as_deref().and_then(|path| Path::new(path).file_name()).map(|name| name.to_string_lossy().into_owned());
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("Chroma1-HD.safetensors"));
        assert_eq!(name(&found.text_encoder).as_deref(), Some("t5xxl_fp16.safetensors"));
        assert_eq!(name(&found.vae).as_deref(), Some("ae.safetensors"));
        let found = find_models(&root, LocalModel::Krea2);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("KreaNoct_V4_int8_convrot.safetensors"));
        assert_eq!(name(&found.text_encoder).as_deref(), Some("qwen3vl_4b_fp8_scaled.safetensors"));
        assert_eq!(name(&found.vae).as_deref(), Some("wan_2.1_vae.safetensors"));
        let found = find_models(&root, LocalModel::Qwen);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("NoctQ_V4_int8_convrot.safetensors"));
        assert_eq!(name(&found.text_encoder).as_deref(), Some("qwen3vl_8b_int8_convrot.safetensors"));
        assert_eq!(name(&found.vae).as_deref(), Some("qwen_image_2.1_vae_bf16.safetensors"));
        let found = find_models(&root, LocalModel::ZImage);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("z_image_turbo_bf16.safetensors"));
        std::fs::write(models.join("diffusion_models").join("ZITx_v1-q8_0.gguf"), b"x").unwrap();
        let found = find_models(&root, LocalModel::ZImage);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("ZITx_v1-q8_0.gguf"));
        std::fs::write(models.join("diffusion_models").join("ZITx_v1-q8_0-fixed.gguf"), b"x").unwrap();
        let found = find_models(&root, LocalModel::ZImage);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("ZITx_v1-q8_0-fixed.gguf"));
        assert_eq!(name(&found.text_encoder).as_deref(), Some("qwen_3_4b.safetensors"));
        assert_eq!(name(&found.vae).as_deref(), Some("ae.safetensors"));
        let found = find_models(&root, LocalModel::WanText);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("wan2.2_t2v_low_noise_14B_fp8_scaled.safetensors"));
        assert_eq!(name(&found.high_noise_model).as_deref(), Some("wan2.2_t2v_high_noise_14B_fp8_scaled.safetensors"));
        assert_eq!(name(&found.text_encoder).as_deref(), Some("umt5_xxl_fp8_e4m3fn_scaled.safetensors"));
        assert_eq!(name(&found.vae).as_deref(), Some("wan_2.1_vae.safetensors"));
        /* Only the low-noise file of the image-to-video pair is there yet. */
        let found = find_models(&root, LocalModel::WanImage);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("Wan2.2-I2V-A14B-LowNoise-Q8_0.gguf"));
        assert_eq!(found.high_noise_model, None);
        std::fs::write(models.join("diffusion_models").join("Wan2.2-I2V-A14B-HighNoise-Q8_0.gguf"), b"x").unwrap();
        let found = find_models(&root, LocalModel::WanImage);
        assert_eq!(name(&found.diffusion_model).as_deref(), Some("Wan2.2-I2V-A14B-LowNoise-Q8_0.gguf"));
        assert_eq!(name(&found.high_noise_model).as_deref(), Some("Wan2.2-I2V-A14B-HighNoise-Q8_0.gguf"));
        assert_eq!(find_models(&root.join("nowhere"), LocalModel::Qwen), FoundModels::default());
        let _ = std::fs::remove_dir_all(&root);
    }
}
