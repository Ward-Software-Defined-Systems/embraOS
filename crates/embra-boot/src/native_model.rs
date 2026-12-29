//! Native models (experimental): what embrad, the brain and the updater
//! agree on. A native model is a GGUF file on DATA that a build of
//! llama.cpp's server runs on this machine, on a socket root alone reaches;
//! the brain asks it as one more OpenAI-compatible endpoint.
//!
//! The catalogue names the models: each is two files of one revision of a
//! repository, the model itself and the file it reads images through (its
//! projector), each with its size and its sha256, so what runs is what was
//! tested. A model whose image file is not on the machine runs and reads
//! text alone.
//!
//! One job at a time changes the models' directory (an install, an import,
//! a check, a removal): a lock on a file in it, which the updater takes and
//! any reader can ask about.
//!
//! Four records, one `key=value` a line. Each has one parser, and a record
//! is taken whole or not at all: a line the parser does not accept refuses
//! the record, and the reason is a sentence for the operator.
//!
//! ```text
//! /embra/state/native-model/settings        the brain writes, embrad follows
//!     model=qwen3.8-27b
//!     context=65536
//! /embra/state/native-model/terms/<model>   the brain writes; the updater, embrad and the
//!     policy=Model Acceptable Use Policy    web console read. The operator accepted the
//!     reviewed=July 15, 2026                terms the model's maker releases it with, as
//!     at=1764183000                         the catalogue read them; without the record
//!     by=command                            such a model is not installed, imported or loaded
//!                                           (Inkling 2 Mini, and Muse Glimmer 1.5 30B's two)
//! /run/embra/native-model-status            embrad writes, the brain reads
//!     state=ready
//!     model=qwen3.8-27b
//!     context=65536
//!     pid=412
//!     since=96
//!     exits=0
//!     images=yes                            the server was started with the image file
//! /embra/data/models/qwen3.8-27b/verified    the updater writes, embrad reads
//!     file=Qwen3.8-27B-Q4_K_M.gguf
//!     bytes=17005351136
//!     sha256=4fc2219c…
//!     mtime=1763829000.123456789
//! /embra/data/models/qwen3.8-27b/verified-images    the same, of the image file
//! ```

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Where the services' keys are kept while the machine runs: root's alone
/// (0700), on the tmpfs, made by embrad.
pub const KEYS_DIR: &str = "/run/embra/keys";
/// The UNIX socket the model server listens on, beside its key in the
/// directory root alone enters: a process of another user can neither reach
/// the server nor stand in its place, which on a port of loopback any
/// process could while the server was away. llama.cpp's server takes a
/// `--host` that ends in `.sock` for such a path. The brain is its one
/// client, beside embrad's looks at it, and sends the server's key
/// ([`KEY_PATH`]).
pub const SOCKET_PATH: &str = "/run/embra/keys/model-server.sock";
/// The base the brain's requests are built on: a name of the model server's
/// own under `localhost`, as the other services have. It names no port: a
/// request built on it goes over the socket ([`SOCKET_PATH`]) and over
/// nothing else.
pub const BASE_URL: &str = "http://model-server.localhost";
/// The model server's API key (llama.cpp's `--api-key-file`): embrad makes
/// a new one at every start of the server, the server reads it by its path
/// and the brain sends it; no other user reads it, and no argument carries
/// it.
pub const KEY_PATH: &str = "/run/embra/keys/model-server.key";

/// The key in a key file: its one line, when it is one; `None` without a
/// file or with an empty one.
pub fn read_key(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let key = text.trim();
    (!key.is_empty() && !key.contains(char::is_whitespace)).then(|| key.to_string())
}

/// The model server, a build of llama.cpp's `llama-server`.
pub const SERVER_PATH: &str = "/usr/bin/llama-server";
/// The CPU backends it loads one of when it starts, by what the processor
/// can do.
pub const BACKEND_DIR: &str = "/usr/lib/llama-cpp";
/// What a backend's file is called there: `libggml-cpu-<name>.so`, one for
/// each family of instruction sets (`haswell`, `armv8.2_2`).
pub const BACKEND_FILE_PREFIX: &str = "libggml-cpu-";
pub const BACKEND_FILE_SUFFIX: &str = ".so";
/// What embrad asks the server's program, to learn which backend its loader
/// takes on this processor and which GPUs it can run a model on: the list of
/// devices, at the verbosity that shows the loader's own lines and the
/// Vulkan backend's line for each device. The program loads its backends as
/// a server does, writes `load_backend: loaded CPU backend from <file>`,
/// lists the devices of its GPU backends ([`devices_of_answer`]) and ends;
/// no model is read. The server itself runs below that verbosity and never
/// writes those lines, and its memory map is no answer either: a C library
/// that never unloads keeps every backend the loader looked at mapped.
pub const BACKEND_QUESTION: [&str; 3] = ["-lv", "5", "--list-devices"];
/// The words of the loader's line that stand before the file's path.
const BACKEND_LOADED: &str = "loaded CPU backend from ";
/// The head of the list of devices in the program's answer.
const DEVICES_HEAD: &str = "Available devices:";
/// A backend's name is short: `sapphirerapids` is the longest the builds make.
const BACKEND_NAME_MAX: usize = 40;

/// The model files, a directory a model. On DATA, and outside the snapshots
/// and restores of STATE and DATA: a model is downloaded again, not backed
/// up.
pub const MODELS_DIR: &str = "/embra/data/models";

/// What the model server's GPU drivers keep of the code they compile for
/// the GPU: Mesa's compiled shaders (a Vulkan backend's pipelines, on an AMD
/// or Intel GPU) and the kernels NVIDIA's driver compiles from PTX for a GPU
/// the build has no machine code for. On DATA and outside the snapshots and
/// restores, like the models: it is the machine's, and kept across boots.
/// Each driver keys what it keeps on the GPU and its own build, and passes
/// over what another wrote.
pub const SHADER_CACHE_DIR: &str = "/embra/data/native-model-cache";
/// The directory of the settings on STATE.
pub const SETTINGS_DIR: &str = "/embra/state/native-model";
/// The settings: the model embrad keeps loaded.
pub const SETTINGS_PATH: &str = "/embra/state/native-model/settings";
/// The operator's acceptances of the models' terms, a record a model: beside
/// the settings, so on STATE and in its snapshots.
pub const TERMS_DIR: &str = "/embra/state/native-model/terms";
/// The directory's name beside the settings.
const TERMS_SUBDIR: &str = "terms";
/// What embrad made of the settings.
pub const STATUS_PATH: &str = "/run/embra/native-model-status";
/// What the model server printed since this boot.
pub const LOG_PATH: &str = "/embra/ephemeral/native-model.log";

/// Where the model files are downloaded from.
pub const DOWNLOAD_BASE: &str = "https://huggingface.co";

/// The context window a model is given when the operator names none
/// (William, 2026-11-22).
pub const DEFAULT_CONTEXT: u32 = 65_536;
/// The smallest window a model can be given. The server runs with less, and
/// nothing embraOS sends fits under it; 0 would mean the model's own largest.
pub const SMALLEST_CONTEXT: u32 = 1_024;
/// The tokens of an image for the catalogue's models: what the Qwen models'
/// server asks for at least ("Qwen-VL models require at minimum 1024 image
/// tokens"), and at most as well. Measured with the 4B: small text misread
/// at the server's own default, read right at this. For Inkling 2 Mini it
/// is the most alone: its server reads an image at the image's own size and
/// scales none up, so a small image is fewer tokens (a screenshot of 1,280
/// by 800 is 672). For Muse Glimmer 1.5 30B it is the most alone as well:
/// its projector sizes an image itself (its card allows 4,096 tokens an
/// image): a screenshot of 1,280 by 800 came to 1,002 tokens under this
/// ceiling, and a picture of 448 by 448 to 258.
pub const IMAGE_TOKENS: u32 = 1_024;

/// The name of a model's verification record, in the model's directory.
const VERIFIED_FILE: &str = "verified";
/// The record of its image file, beside it.
const VERIFIED_IMAGES_FILE: &str = "verified-images";
/// The file a model job locks, in the models' directory.
const JOB_LOCK_FILE: &str = ".lock";
/// What a download is called until it is whole: the file's name and this.
const PARTIAL_SUFFIX: &str = ".partial";
/// How much of a record's line a refusal quotes.
const SHOWN: usize = 120;
/// How long a status's reason is at most.
const REASON_MAX: usize = 300;

/// One of a model's two files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// The model itself.
    Model,
    /// What the model reads images through (its projector). Without it the
    /// model runs and reads text alone.
    Images,
}

impl Part {
    /// Both, the model first: it is what a machine needs to run one at all.
    pub const ALL: [Part; 2] = [Part::Model, Part::Images];

    /// What the operator reads.
    pub fn words(self) -> &'static str {
        match self {
            Part::Model => "model file",
            Part::Images => "image file",
        }
    }
}

/// A file of the catalogue: its name, in the repository and on DATA, its
/// size and its sha256, lower-case hex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogueFile {
    pub file: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// What the model server keeps in use with a model, in MiB, as measured:
/// llama.cpp as the image builds it for x86-64, started with embrad's
/// arguments on the build server. It is the server's own memory when it has
/// loaded the model, and the part of the model's file it goes on reading
/// from. The server's resident memory right after a load is more than that
/// (6,305 MiB for the 4B at the default window, where 4,805 are in use): it
/// copies the larger part of the weights into a layout of its own, and the
/// pages of the file it copied from stay until the kernel wants them. So
/// the figure was read after the kernel had taken back every page of the
/// server it could (a memory group's reclaim, without swap) and two more
/// answers had been asked for. It came out the same to 2 MiB for two files
/// of the 4B, and two of the 9B, that are quantised differently. The server
/// copies nothing of a file at BF16, whose figure is its own (below). The
/// window's part lies on one line to 2 MiB over 32,768, 65,536 and 131,072
/// tokens.
///
/// The figure holds nothing the server keeps of a prompt: it is read with
/// the prompt cache off and no checkpoints kept (`--cache-ram 0
/// --ctx-checkpoints 0`). With embrad's own limits the method's three short
/// prompts stay in the server, 101 MiB each on the 4B, and that is the
/// growth [`NativeModel::growth_mib`] counts.
///
/// The three Qwen3 models the catalogue had then (the 27B, and the 4B and
/// the 9B that are out of it now) were measured with llama.cpp 1.0.0, and
/// Inkling 2 Mini with 1.1.0. With 1.1.1 as the image builds it now, under glibc, the
/// three Qwen3 figures came out 34 to 36 MiB higher at a window of 32,768
/// tokens and Inkling 2 Mini's own memory 6 MiB higher, and the lines
/// stayed as they are. With llama.cpp's build b13494, which the image
/// builds now, the server's own memory came out 8 to 17 MiB above what it
/// was with 1.1.1 for each of the seven models measured with both at that
/// window (the 4B and the 9B among them), the sizes the server names when
/// it loads a model (its attention cache, its recurrent state) were the
/// same, and the lines stayed as they are again.
/// Muse Glimmer 1.5 30B's two files were measured with that build, the
/// first that reads its image file.
///
/// A model that is a mixture of experts reads, of the part of its file it
/// reads in place, the experts a token is routed to, so two short answers
/// reach a part of it alone. Inkling 2 Mini's figure was read after 48
/// answers on subjects far apart, when the file's part had stopped growing:
/// 5,480 MiB after the two answers, 7,235 after six, 7,414 after 48 and
/// less than 1 MiB more for each of the last ten.
///
/// Qwen4 35B-A3B is a mixture of experts too, and beside its experts it
/// looks rows up in a table of n-gram embeddings, sixteen rows for a token:
/// 13,428 MiB of its file, which no text reads whole. So it takes less
/// than its file at every window (the 27B's BF16 build does at a window of
/// 32,768 tokens, its own figure below). Its own memory is 16,063 MiB
/// at a window of 32,768 tokens, and of its file it had read 2,770 MiB
/// after the two answers, 4,810 after six and 5,558 after the same 48,
/// with about 10 MiB more for each of the last ten: the table's rows that
/// a text first needs. The figure is the 48 answers'; what a session reads
/// beyond it are pages of the file, which the kernel takes back when it
/// wants them. It was measured with llama.cpp 1.1.1 as the image builds it
/// under glibc.
///
/// Qwen3.8 27B at BF16 copies none of its weights: the server multiplies
/// them where they are in the file. Its own memory is the window's part and
/// little more, 2,317 MiB at a window of 32,768 tokens, and the rest is the
/// 48,900 MiB of the file that it reads at every token: the whole file but
/// the table of token embeddings (2,425 MiB, of which a token reads one
/// row) and the block for drafting (810 MiB, which it does not read). It
/// was measured with llama.cpp 1.1.1 as the image builds it under glibc.
///
/// Muse Glimmer 1.5 30B is a dense model of 52 layers, of which every
/// fourth attends to the whole prompt and the other 39 to a window of 2,048
/// tokens. So its window costs little: the server keeps the keys and values
/// of 13 layers for every token (416 MiB for 32,768 tokens, as it says when
/// it loads the model) and those of the 39 for the window alone (97.5 MiB
/// whatever the window). Of Meta's own Q4_K file it copies everything but
/// the table of token embeddings (721 MiB, a row a token), so the figure is
/// a little under the file's size at a window of 32,768 tokens. Of the file
/// at BF16 it copies nothing: its own memory is 691 MiB at that window, and
/// the rest is the file but its table of token embeddings (2,565 MiB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    /// In use when the model is loaded with a window of 32,768 tokens,
    /// without its image file.
    pub at_32768: u32,
    /// What 32,768 tokens of window more add, and as many fewer take away.
    pub per_32768: u32,
    /// What the image file adds when the server is started with it.
    pub images: u32,
    /// What the first image the model reads adds, and the server keeps.
    pub first_image: u32,
    /// One position the server keeps of a prompt to return to (a
    /// checkpoint): the model's recurrent state, as the server says its
    /// size when it loads the model (50.25 MiB for the 4B and the 9B,
    /// 149.62 MiB for the 27B). Inkling 2 Mini's is its recurrent state
    /// (3.66 MiB) and the caches of the layers that attend to a window of
    /// 1,024 tokens: 163.67 MiB for a position past that window, as the
    /// server says when it keeps one. Qwen4 35B-A3B's is its recurrent
    /// state, 63.09 MiB. Muse Glimmer 1.5 30B has no recurrent state: a
    /// position is the caches of its 39 layers that attend to a window of
    /// 2,048 tokens, 78.02 MiB for a position past that window, as the
    /// server says when it keeps one (39 KiB a token before it).
    pub checkpoint: u32,
    /// What a prompt the server keeps for later takes for every 1,024
    /// tokens of it: the attention cache of that many tokens (32 MiB with
    /// the eight attention layers of the 4B and the 9B, 64 MiB with the
    /// 27B's sixteen, 32 MiB with the eight passes of Inkling 2 Mini's
    /// layers that attend to the whole prompt, 25 MiB with Qwen4 35B-A3B's
    /// ten, which keep two heads' keys and values and an index's keys, 13
    /// MiB with the thirteen layers of Muse Glimmer 1.5 30B that attend to
    /// the whole prompt: a prompt of 3,355 tokens came to 120.66 MiB with
    /// the 78 of the other layers' window).
    pub state_per_1024: u32,
}

/// The terms a model's maker releases it with beside its licence: a policy
/// on its use. The operator accepts them on a machine before the model is
/// first installed, imported or loaded there (LICENSE, Section 5 and
/// Schedule A), and the acceptance is a record on STATE ([`Accepted`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsePolicy {
    /// The policy's name, as its maker calls it.
    pub name: &'static str,
    /// Where its maker publishes it.
    pub url: &'static str,
    /// The policy's own date ("last updated") as it was read when the
    /// catalogue took the model; for a policy that carries no date, the day
    /// its maker published the text that was read. An acceptance is of the
    /// policy of that date: a release that read a later one asks again.
    pub reviewed: &'static str,
    /// What the operator is shown before accepting, word for word: one
    /// constant a model, so that a change of wording is one edit.
    pub notice: &'static str,
}

/// The family a model is of: how its server is told to think, and with
/// which sampling. What each family takes is the brain's to know
/// (`provider/openai_compat/native.rs`, from the models' own cards).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// Thinking is on or off, and nothing between: Qwen3.5's. No model of
    /// the catalogue is of it since Qwen3.5 4B and Qwen3.5 9B were taken
    /// out; a name the catalogue does not have is still shaped as it (the
    /// brain's `family_of`).
    Qwen35,
    /// Thinking is on or off, and when on at one of the levels of effort
    /// the model's chat template names; it refuses any other word.
    Qwen38,
    /// Thinking has no switch: the model always thinks, at one of the levels
    /// of effort its chat template names, down to a least at which it still
    /// thinks a little. It refuses any other word.
    Inkling2,
    /// Thinking is on or off, and when on at one of the three levels of
    /// effort the model's chat template names, the middle one when none is
    /// named. It refuses any other word, and a level beside the switch
    /// turned off.
    Qwen4,
    /// Thinking has no switch: the model always thinks, at one of the four
    /// levels of effort its chat template names, the highest when none is
    /// named, and at the least it still thinks a little. It refuses any
    /// other word.
    Glimmer15,
}

/// A model of the catalogue: two files of one revision of a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeModel {
    /// The name the operator types, the model's directory, and the name the
    /// server answers to.
    pub id: &'static str,
    /// The name the operator reads.
    pub label: &'static str,
    /// The model's own name, as its maker calls it: what the model is told it
    /// is, and what LICENSE's Schedule A names. Two files of one model share
    /// it, and their labels tell them apart.
    pub name: &'static str,
    /// Whose model it is, as the model itself is told: what stands after
    /// "a model of". A small model asked who made it otherwise names
    /// another maker as often as its own.
    pub maker: &'static str,
    /// Its family: how a request to it is shaped.
    pub family: Family,
    /// The file's name, in the repository and on DATA.
    pub file: &'static str,
    /// How the weights were quantised, for the listing: BF16 for a file that
    /// keeps them as its maker stores them.
    pub quantisation: &'static str,
    /// The file's size.
    pub bytes: u64,
    /// The file's sha256, lower-case hex.
    pub sha256: &'static str,
    /// The file the model reads images through, of the same revision.
    pub images: CatalogueFile,
    /// How many tokens the model server makes of an image at most, and for
    /// a model whose server scales a small image up, at least as well: the
    /// server's own figure for the Qwen models is too few for small text
    /// (it says so when it loads one), and without a ceiling a large image
    /// is four times the tokens and six times the wait.
    pub image_tokens: u32,
    /// The repository under [`DOWNLOAD_BASE`].
    pub repository: &'static str,
    /// The repository's revision the file is taken from.
    pub revision: &'static str,
    /// The licence of the weights.
    pub licence: &'static str,
    /// The policy on its use that its maker releases it with, when there is
    /// one beside the licence.
    pub use_policy: Option<UsePolicy>,
    /// The window it is given when the operator names none.
    pub default_context: u32,
    /// The largest window the model was trained for, as its own
    /// configuration gives it.
    pub largest_context: u32,
    /// What the model server takes with it, as measured.
    pub memory: Memory,
    /// Whether the file carries a block for drafting tokens ahead of the
    /// model (`<architecture>.nextn_predict_layers` in the file's own
    /// metadata), which the model server uses in a boot that asks for it
    /// (`embra.nativedraft=on`) and leaves unread otherwise.
    pub drafts: bool,
    /// Whether the two files are this project's own conversion of the
    /// maker's weights, named `<name>-<quantisation>.gguf` and
    /// `mmproj-<name>-F16.gguf` (BF16 for a model kept at BF16), or the
    /// maker's own GGUF files, copied unchanged under the maker's names and
    /// formats (Prism ML's Ternary Bonsai 2.5 27B).
    pub converted: bool,
}

/// The checkpoints a prompt keeps at most: positions the server can return
/// to when a prompt comes back changed (the reasoning of the last answer is
/// sent again to every family the catalogue has, so the next turn goes on
/// from where the server stood; a turn that is kept without its reasoning,
/// one that was stopped or cut, returns to the end of its own prompt).
/// llama.cpp's own number, named so that the cache's limit and it agree.
pub const CHECKPOINTS_MAX: u64 = 32;

/// The maker of the Qwen models, as a model of theirs is told.
const QWEN: &str = "Alibaba's Qwen family";
/// The maker of Inkling, as the model is told.
const THINKING_MACHINES: &str = "Thinking Machines Lab";
/// The maker of Bonsai, as the model is told: a build of Qwen3.8 27B that
/// Prism ML made, and the one model of the catalogue whose family (Qwen3.8's
/// template) is another maker's.
const PRISM_ML: &str = "Prism ML";
/// The maker of Muse Glimmer, as the model is told: the name its own chat
/// template gives it ("trained by Meta Superintelligence Labs"), so that
/// the two sentences it reads agree. LICENSE's Schedule A names the
/// licensor.
const META: &str = "Meta Superintelligence Labs";

/// What the operator is shown before Inkling 2 Mini is first installed,
/// imported or loaded on a machine. The wording is the operator's licence
/// review's (2026-11-26, its last sentence 2026-12-28) and stays in step with
/// LICENSE, Schedule A, Section A.3: it is changed there first, and here as
/// it is given.
const INKLING_2_MINI_NOTICE: &str = "\
Inkling 2 Mini is a model of Thinking Machines Lab, Inc. It is licensed
under the Apache License 2.0 and comes with Thinking Machines' Model
Acceptable Use Policy:
https://thinkingmachines.ai/model-acceptable-use-policy/
By installing or using it you accept that policy, and you answer for
anyone you let use it through this machine (LICENSE, Section 5 and
Schedule A).

Known limitations, from its model card: it can state false information
as fact, get caught in repetitive reasoning, use tools unreliably, and
delete or overwrite files without asking. Do not rely on it for medical,
legal or safety-critical decisions. While a native model leads, it is
itself the judge of the replicant check.";

/// Thinking Machines' policy for the models it releases, as read on
/// 2026-11-26 (the page's "Last updated July 15, 2026").
const THINKING_MACHINES_POLICY: UsePolicy = UsePolicy {
    name: "Model Acceptable Use Policy",
    url: "https://thinkingmachines.ai/model-acceptable-use-policy/",
    reviewed: "July 15, 2026",
    notice: INKLING_2_MINI_NOTICE,
};

/// What the operator is shown before Muse Glimmer 1.5 30B is first installed,
/// imported or loaded on a machine, for each of its two files. The
/// wording is the operator's (2026-12-22, its last sentence 2026-12-28) and
/// stays in step with LICENSE, Schedule A, Section A.4: it is changed there
/// first, and here as it is given. It names the model's repository and the policy's file: the
/// policy's own address is longer than a line of a console.
const MUSE_GLIMMER_1_5_NOTICE: &str = "\
Muse Glimmer 1.5 30B is a model of Meta Platforms, Inc. It is licensed
under the Apache License 2.0 and comes with Meta's Muse Glimmer Usage
Policy, the file USAGE_POLICY.md in the model's repository:
https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B
By installing or using it you accept that policy, and you answer for
anyone you let use it through this machine (LICENSE, Section 5 and
Schedule A). Meta does not intend the model for anyone under 18.

Known limitations, from its model card: it can give inaccurate, biased
or objectionable answers and make errors in multi-step reasoning, and
its safeguards can be weakened by modifying it. Meta recommends a
person's confirmation before actions that cannot be undone. While a
native model leads, it is itself the judge of the replicant check.";

/// Meta's policy for Muse Glimmer, as read on 2026-12-22 in the model's
/// repository at revision `4bc2b4050e6e7ea0d989131dbe55d7eb5b1a72aa`
/// (`USAGE_POLICY.md`, sha256 `d04f6dc1…81056af`, the same file in the
/// repository of Meta's GGUF files). The policy carries no date: Meta
/// published the file with the model on 2026-12-18, the day both
/// repositories' histories begin with, and that is the date an acceptance
/// is of.
const META_GLIMMER_POLICY: UsePolicy = UsePolicy {
    name: "Muse Glimmer Usage Policy",
    url: "https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B/blob/main/USAGE_POLICY.md",
    reviewed: "December 18, 2026",
    notice: MUSE_GLIMMER_1_5_NOTICE,
};

/// The native models: this project's own conversions of their makers'
/// weights (William, 2026-11-23: "converting Qwen's weights ourselves and
/// uploading"; 2026-11-26, of Inkling 2 Mini: "let's move forward with
/// making Inkling a native model option"), published under `William-WSDS`,
/// each repository with a card that names the source revision, the commands
/// and the hashes. Each is the maker's own repository at one revision,
/// converted to GGUF and quantised to Q4_K_M with the llama.cpp the image's
/// model server was built from when it was made: 1.0.0 for Qwen3.8 27B,
/// 1.1.0 for Inkling 2 Mini, whose architecture 1.0.0 does not
/// know, and 1.1.1 for Qwen4 35B-A3B, whose architecture 1.1.0 does not
/// know; and Qwen3.8 27B once more, converted with 1.1.1 and kept at BF16
/// (below). Each file was hashed where it was made; the hub's own record of
/// each published file says the same size and sha256, and a second
/// conversion gave the same bytes.
///
/// Inkling 2 Mini's maker publishes the weights already quantised: the
/// experts at four bits and at eight, and nothing at full precision. The
/// converter expands them and the quantiser writes them a second time, as
/// Q4_K where that format fits and as Q8_0 and Q5_0 where it does not (the
/// down-projection experts have 1,152 columns, which its blocks of 256 do
/// not divide). A file that keeps the maker's own four-bit experts is
/// closer to the checkpoint (a mean KL divergence of 0.0055 against this
/// file's 0.0245, on 10,240 tokens) and reads a prompt 30 % slower on an
/// x86 processor with AVX2; the pinned llama.cpp's converter cannot write
/// one.
///
/// An image file holds its weights as F16, and not as BF16, the format Qwen
/// stores them in. llama.cpp 1.0.0 has vector code for F16 weights on Arm
/// and on x86 (`ggml_vec_dot_f16`, and the matrix product of
/// `llamafile/sgemm.cpp`), and for BF16 weights on x86 alone: an Arm
/// processor multiplies them one value at a time. From the BF16 files this
/// catalogue had first, four cores of an Apple Silicon machine took 11 to 14
/// minutes to encode one image, and four threads of an x86 processor with
/// AVX2 half a minute. With AVX2 the two formats take the same time. F16
/// cannot hold the smallest values of BF16: of a projector's values 0.03 to
/// 0.05 % differ between the two, by 3e-8 at most.
///
/// Qwen3.8 27B is here twice: quantised to Q4_K_M, and as Qwen stores its
/// weights, BF16 (William, 2026-12-12: "I want to add the BF16 version to
/// the catalog"). The BF16 file is the one the Q4_K_M file was quantised
/// from, and the converters of llama.cpp 1.0.0 and 1.1.1 write it byte for
/// byte the same, as they write its projector. llama.cpp multiplies BF16
/// weights (read in 1.1.1, and the same text in build b13494) in vector code
/// on x86 from AVX on and on a GPU through CUDA
/// and Vulkan (`ggml_vec_dot_bf16`, the `GGML_TYPE_BF16` case of
/// `llamafile/sgemm.cpp`, the backends' matrix products), and an Arm
/// processor or an x86 processor without AVX one value at a time: on an
/// eight-core x86 processor with AVX2 the model read a prompt of 348 tokens
/// at 6.26 tokens a second and wrote 0.51, and without AVX it read 0.49 and
/// wrote 0.45, its writing bound by the 48,900 MiB it reads for every token.
/// So it is the one entry whose image file is BF16 as well: wherever the
/// model runs at all, BF16 is multiplied in vector code, and the projector
/// then keeps the smallest values F16 cannot hold. On the same processor
/// the projector encoded an image of 1,024 tokens in 19.5 s with AVX2 and
/// in 155.1 s without AVX, and the model read the image's tokens in 164.7 s
/// and in 2,082 s. Its size is its own, which the web console's page goes
/// by to tell an upload's model.
///
/// Ternary Bonsai 2.5 27B is the one entry that is no conversion of ours
/// (William, 2026-12-21: "Let's catalogue 2.5 … download and re-upload to a
/// repo in my space to keep it consistent"): its two files are Prism ML's
/// own, copied byte for byte from `prism-ml/Ternary-Bonsai-2.5-27B-GGUF` at
/// revision `28a7093cc25bc151cc2b284c5570f12ce343fdcf` and published
/// unchanged under Prism ML's names, beside its LICENSE and NOTICE.txt
/// (`converted` is false). The model is Qwen3.8 27B with ternary weights
/// (−1, 0 or +1, with one scale for each group of 128) in a basis rotated by
/// a Hadamard transform that the file declares and the server applies to
/// the activations (`prism.hadamard.*`, read and checked by llama.cpp's
/// `load_hparams_hadamard`, which 1.1.1 has and build b13494 has; a build
/// without that runtime reads the file and writes garbage). Of Prism ML's three packings, `Q2_0` is the
/// one the pinned llama.cpp reads (the other two need Prism ML's fork), and
/// the file with the block for drafting (`-mtp`, block 64 at Q4_0) is the
/// one taken, as the Qwen entries carry theirs. llama.cpp multiplies `Q2_0`
/// (read in 1.1.1, and the same text in build b13494) in vector code on Arm
/// (NEON) and on x86 from AVX2 on (`ggml_vec_dot_q2_0_q8_0`); an x86 processor without AVX2 runs the
/// generic loop, and llamafile's `sgemm.cpp` has no case for it. Its image
/// file is Prism ML's Q8_0, as Prism ML ships no F16 one: llama.cpp has
/// vector code for Q8_0 on Arm and on x86 alike, which is what F16 is
/// chosen for elsewhere. Its chat template is Qwen3.8's, and so is its
/// family. On an x86 processor with AVX2 it read a sample of 692 tokens at
/// 5.2 tokens a second and wrote 4.4, where the Q4_K_M 27B read 13.2 and
/// wrote 3.1 on the same processor (the server repacks Q4_K for the
/// processor's matrix product, `ggml-cpu/repack.cpp`, and not `Q2_0`); with
/// the backend of a processor without AVX it read and wrote about seven
/// times slower (0.7 and 0.63 tokens a second after a short prompt). With
/// its block for drafting it wrote about half as fast on that processor
/// (2.2 against 4.4, 38 to 40 % of the drafted tokens accepted), as drafts
/// have wherever they were measured but once.
///
/// Muse Glimmer 1.5 30B is here twice, as Qwen3.8 27B is (William,
/// 2026-12-21: "two quants of muse-glimmer-1.5:30b (similar to how we have
/// two quants for Qwen3.8-27b)"). Its 4-bit entry is no conversion of ours:
/// Meta trained the model's weights at four bits and publishes them as a
/// Q4_K file with an image file of its own ("stored losslessly as Q4_K", as
/// the file says of itself; the image file's weights are Q8_0 and Q4_1),
/// and the two are copied byte for byte from
/// `meta-models/Muse-Glimmer-1.5-30B-GGUF` at revision
/// `916bf4e6737f6e99751310a7d4c569f21da516aa` under Meta's names, beside
/// its LICENSE and USAGE_POLICY.md (`converted` is false). Its BF16 entry is
/// our conversion of Meta's full-precision weights
/// (`meta-models/Muse-Glimmer-1.5-30B` at revision
/// `4bc2b4050e6e7ea0d989131dbe55d7eb5b1a72aa`) with the converter of
/// llama.cpp's build b13494, the first that writes the model's image file,
/// and its image file is BF16 for the reason the 27B's is: where a model
/// at BF16 runs at all, BF16 is multiplied in vector code. The converter
/// names the tokenizer `llama4` where Meta's own file says `inkling2`; the
/// two differ in one rule of the server (a word that is a token is taken
/// whole), and the server gave both files the same tokens on each of
/// 89,856 lines of text in twenty languages and of code (1.7 million
/// tokens). Its tensors have the names and shapes of Meta's file, and its
/// norm weights are the full-precision checkpoint's own, where Meta's file,
/// made from a checkpoint trained at four bits, differs. llama.cpp 1.1.1
/// ends at the model's image file ("unknown projector type:
/// muse-glimmer-1.5", the type both image files declare).
/// Neither file carries a block for drafting: Meta's drafter is a model of
/// its own (`dflash-…`), which embrad does not load. The model's own
/// largest window is 1,048,576 tokens. On an x86 processor with AVX2 the
/// Q4_K file read a sample of 604 tokens at 14 tokens a second and wrote
/// 3.4, where the Q4_K_M 27B read 13.2 and wrote 3.1 on the same processor,
/// and the BF16 file read 4.0 and wrote 1.2. The brain's tool list comes to
/// about 25,000 tokens in this model's chat template.
///
/// Qwen3.5 4B and Qwen3.5 9B were the catalogue's first two entries and
/// are in it no longer (William, 2026-12-25: "These no longer need to be an
/// option for pulling into embraOS for native"; "they are not usable at
/// all"). Their conversions stay published under `William-WSDS`. What this
/// file says of the 4B and the 9B was measured with them.
pub const CATALOGUE: [NativeModel; 7] = [
    NativeModel {
        id: "qwen3.8-27b",
        label: "Qwen3.8 27B",
        name: "Qwen3.8 27B",
        maker: QWEN,
        family: Family::Qwen38,
        file: "Qwen3.8-27B-Q4_K_M.gguf",
        quantisation: "Q4_K_M",
        bytes: 17_005_351_136,
        sha256: "4fc2219c0f0335e04b92ea446ce9f9cb6584370ac35cc751e340829bdebffa80",
        images: CatalogueFile {
            file: "mmproj-Qwen3.8-27B-F16.gguf",
            bytes: 927_607_008,
            sha256: "cb0a71fe9b84af2552fc6260acf8e9773a29d115c683aba01c72a7ac537b212b",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Qwen3.8-27B-GGUF",
        revision: "ddee62e887833f1494f8a4a4829de841959a94ab",
        licence: "Apache-2.0",
        use_policy: None,
        // The same window as the others (William, 2026-11-23: "keep the 27B
        // default the same").
        default_context: DEFAULT_CONTEXT,
        largest_context: 262_144,
        memory: Memory { at_32768: 17_586, per_32768: 2_050, images: 889, first_image: 587, checkpoint: 150, state_per_1024: 65 },
        drafts: true,
        converted: true,
    },
    NativeModel {
        id: "qwen3.8-27b-bf16",
        label: "Qwen3.8 27B BF16",
        name: "Qwen3.8 27B",
        maker: QWEN,
        family: Family::Qwen38,
        file: "Qwen3.8-27B-BF16.gguf",
        quantisation: "BF16",
        bytes: 54_657_728_736,
        sha256: "53df6ecbb89eea283506942b462c71a432f8c449bb88ddc5d321b7115bd94121",
        images: CatalogueFile {
            file: "mmproj-Qwen3.8-27B-BF16.gguf",
            bytes: 931_145_952,
            sha256: "e43a597863a21bfa48b0fbd4553a771ae4117e25bb172e66f1dbc3fc6d037131",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Qwen3.8-27B-BF16-GGUF",
        revision: "df1697b70592283c46f0a05c9e76def48416ff1c",
        licence: "Apache-2.0",
        use_policy: None,
        default_context: DEFAULT_CONTEXT,
        largest_context: 262_144,
        memory: Memory { at_32768: 51_217, per_32768: 2_048, images: 891, first_image: 380, checkpoint: 150, state_per_1024: 65 },
        drafts: true,
        converted: true,
    },
    NativeModel {
        id: "inkling-2-mini",
        label: "Inkling 2 Mini",
        name: "Inkling 2 Mini",
        maker: THINKING_MACHINES,
        family: Family::Inkling2,
        file: "Inkling-2-Mini-Q4_K_M.gguf",
        quantisation: "Q4_K_M",
        bytes: 17_478_094_272,
        sha256: "d873097c2b3daac06bf3881d0cc19a141c24226d596485031eb8125f677633b7",
        images: CatalogueFile {
            file: "mmproj-Inkling-2-Mini-F16.gguf",
            bytes: 639_348_512,
            sha256: "13d35746643982d977c5ffdb593e987768dd355b8b5531c3103d51f3f0b21df7",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Inkling-2-Mini-GGUF",
        revision: "e8984e8cea919d6ce98eb7bc2597903307bc0393",
        licence: "Apache-2.0",
        use_policy: Some(THINKING_MACHINES_POLICY),
        default_context: DEFAULT_CONTEXT,
        largest_context: 1_048_576,
        memory: Memory { at_32768: 17_887, per_32768: 1_025, images: 614, first_image: 154, checkpoint: 164, state_per_1024: 32 },
        drafts: false,
        converted: true,
    },
    NativeModel {
        id: "qwen4-35b-a3b",
        label: "Qwen4 35B-A3B",
        name: "Qwen4 35B-A3B",
        maker: QWEN,
        family: Family::Qwen4,
        file: "Qwen4-35B-A3B-Q4_K_M.gguf",
        quantisation: "Q4_K_M",
        bytes: 36_078_191_936,
        sha256: "ba347f0f774c9bd6d408195f764f33b4c23be9f4e3400d0ce95796697460d08c",
        images: CatalogueFile {
            file: "mmproj-Qwen4-35B-A3B-F16.gguf",
            bytes: 899_283_168,
            sha256: "96366d806953a079b225b2357bda77c5bed90712d0147e2815f6747667c7bbad",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Qwen4-35B-A3B-GGUF",
        revision: "9aa5dbddfa29dd38a1e040921b2854fcb95ac951",
        licence: "Apache-2.0",
        use_policy: None,
        default_context: DEFAULT_CONTEXT,
        largest_context: 1_048_576,
        memory: Memory { at_32768: 21_621, per_32768: 800, images: 863, first_image: 323, checkpoint: 64, state_per_1024: 26 },
        drafts: true,
        converted: true,
    },
    NativeModel {
        id: "bonsai-2.5-27b",
        label: "Ternary Bonsai 2.5 27B",
        name: "Ternary Bonsai 2.5 27B",
        maker: PRISM_ML,
        family: Family::Qwen38,
        file: "Ternary-Bonsai-2.5-27B-Q2_0-mtp.gguf",
        quantisation: "Q2_0",
        bytes: 7_912_178_944,
        sha256: "b0f83de8481c3200c529aef5fb495dbfedf2a4a3f017f7a3ea0a69c67be1d306",
        images: CatalogueFile {
            file: "Ternary-Bonsai-2.5-27B-mmproj-Q8_0.gguf",
            bytes: 629_246_976,
            sha256: "6807ede61d570bb86ba34b756a0fa109edc33668604de867c6ea6d8f1d631903",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Ternary-Bonsai-2.5-27B-GGUF",
        revision: "27a70732b0859844dd064948106f94906e7bdaf5",
        licence: "Apache-2.0",
        use_policy: None,
        default_context: DEFAULT_CONTEXT,
        largest_context: 262_144,
        memory: Memory { at_32768: 9_311, per_32768: 2_049, images: 626, first_image: 314, checkpoint: 150, state_per_1024: 65 },
        drafts: true,
        converted: false,
    },
    NativeModel {
        id: "muse-glimmer-1.5-30b",
        label: "Muse Glimmer 1.5 30B",
        name: "Muse Glimmer 1.5 30B",
        maker: META,
        family: Family::Glimmer15,
        file: "Muse-Glimmer-1.5-30B-INT4-Q4_K.gguf",
        quantisation: "Q4_K",
        bytes: 15_686_273_440,
        sha256: "ded20b3bb3e98b9872a53e6e4c59b4b2e4c77d793c9559ac5c534d415addeb91",
        images: CatalogueFile {
            file: "mmproj-Muse-Glimmer-1.5-30B-INT4.gguf",
            bytes: 1_664_293_760,
            sha256: "7b7ccaf0d05732d42c6c41add16616086cffdf426c7c55b9460db82429da2827",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Muse-Glimmer-1.5-30B-GGUF",
        revision: "c684e70b631bacc68d7e43fbe17a924840224312",
        licence: "Apache-2.0",
        use_policy: Some(META_GLIMMER_POLICY),
        default_context: DEFAULT_CONTEXT,
        largest_context: 1_048_576,
        memory: Memory { at_32768: 14_941, per_32768: 417, images: 1_599, first_image: 495, checkpoint: 78, state_per_1024: 13 },
        drafts: false,
        converted: false,
    },
    NativeModel {
        id: "muse-glimmer-1.5-30b-bf16",
        label: "Muse Glimmer 1.5 30B BF16",
        name: "Muse Glimmer 1.5 30B",
        maker: META,
        family: Family::Glimmer15,
        file: "Muse-Glimmer-1.5-30B-BF16.gguf",
        quantisation: "BF16",
        bytes: 55_725_521_152,
        sha256: "73083611e89b1bc0104c01107200b87b0ba7764caeba8f3da842fc677194226e",
        images: CatalogueFile {
            file: "mmproj-Muse-Glimmer-1.5-30B-BF16.gguf",
            bytes: 3_852_786_816,
            sha256: "44a077021f6f10132d6b3d1d5d2da60474b7177c74ee21c7a6fcfa5856abd790",
        },
        image_tokens: IMAGE_TOKENS,
        repository: "William-WSDS/Muse-Glimmer-1.5-30B-BF16-GGUF",
        revision: "aa186ce181898b9b13efd6e92ec82242f14f5bbe",
        licence: "Apache-2.0",
        use_policy: Some(META_GLIMMER_POLICY),
        default_context: DEFAULT_CONTEXT,
        largest_context: 1_048_576,
        memory: Memory { at_32768: 51_278, per_32768: 416, images: 3_686, first_image: 533, checkpoint: 78, state_per_1024: 13 },
        drafts: false,
        converted: true,
    },
];

/// What a record that names a model the catalogue does not have is refused
/// with, after the record's own line (`model=<name>: …`): the settings
/// another release wrote for a model this one's catalogue does not have.
pub const NOT_A_MODEL: &str = "not a native model this release knows";

/// The model of this name.
pub fn by_id(id: &str) -> Option<&'static NativeModel> {
    CATALOGUE.iter().find(|m| m.id == id)
}

/// Whether `name` could be a model's id: a directory's name that begins
/// with a lower-case letter or a digit and holds those, dots and dashes
/// alone, as every id a catalogue has had.
pub fn id_shaped(name: &str) -> bool {
    file_name_ok(name)
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

/// The directories under the models' directory that are no model of this
/// release's catalogue: what a release whose catalogue has other models
/// left on DATA, an earlier one (Qwen3.5 4B and Qwen3.5 9B, taken out of
/// the catalogue on 2026-12-25) or, on a machine that booted its other
/// slot, a later one. Their names, sorted. Nothing loads such a directory and no
/// install touches it; the operator removes it by its name
/// (`/native remove`, the updater's `model-remove-other`). A name no id
/// could be is left out, since no release wrote it, and so is what is no
/// directory of its own: a file (the job's lock), a link.
pub fn others(models: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(models) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| id_shaped(name) && by_id(name).is_none())
        .collect();
    names.sort();
    names
}

impl NativeModel {
    /// One of the model's two files, as the catalogue names it.
    pub fn part(&self, part: Part) -> CatalogueFile {
        match part {
            Part::Model => CatalogueFile { file: self.file, bytes: self.bytes, sha256: self.sha256 },
            Part::Images => self.images,
        }
    }

    /// What the model server keeps in use when it has loaded the model with
    /// this window, in MiB: the measured line, with the image file's part
    /// when the server is started with it.
    pub fn loaded_mib(&self, context: u32, images: bool) -> u64 {
        let window = (i64::from(context) - 32_768) * i64::from(self.memory.per_32768) / 32_768;
        let loaded = i64::from(self.memory.at_32768) + window + if images { i64::from(self.memory.images) } else { 0 };
        loaded.max(0) as u64
    }

    /// The limit of the server's prompt cache for a window, in MiB: embrad
    /// starts the server with it. The server keeps the state of an earlier
    /// prompt in memory and takes it back when that prompt returns, which
    /// spares reading the tool list again after another prompt went
    /// between (the `native_ask` tool, a step of Learning Mode): 3 s in
    /// place of 266 s for the whole list with Qwen3.5 4B, a model the
    /// catalogue had then, on the build server.
    /// llama.cpp's own limit for that cache is 8 GiB whatever the window,
    /// and every short prompt that went between stays in it with its
    /// checkpoints (152 MiB for one of 28 tokens on the 4B). Here the limit
    /// is what one prompt that fills the window comes to with all its
    /// checkpoints, so the prompt a session returns to always fits and the
    /// cache is a function of the model and the window. A kept prompt is
    /// its recurrent state, a little under a MiB of its own, and its
    /// attention cache (measured on the 4B from the server's lines: 51.1
    /// MiB and 32.02 MiB for every 1,024 tokens, a checkpoint 50.251 MiB).
    pub fn cache_mib(&self, context: u32) -> u64 {
        let (checkpoint, per_1024) = (u64::from(self.memory.checkpoint), u64::from(self.memory.state_per_1024));
        (checkpoint + 1) + CHECKPOINTS_MAX * checkpoint + u64::from(context).div_ceil(1024) * per_1024
    }

    /// How far the model server's memory can grow from there as a session
    /// goes on, in MiB: the positions it keeps of the prompt it holds
    /// ([`CHECKPOINTS_MAX`] of them), what it may keep of earlier prompts
    /// ([`Self::cache_mib`], its limit), and what reading an image takes.
    pub fn growth_mib(&self, context: u32, images: bool) -> u64 {
        CHECKPOINTS_MAX * u64::from(self.memory.checkpoint) + self.cache_mib(context) + if images { u64::from(self.memory.first_image) } else { 0 }
    }

    /// Which of the model's files has this size, when one has: how an
    /// upload that names the model says which file it brings.
    pub fn part_of_size(&self, bytes: u64) -> Option<Part> {
        Part::ALL.into_iter().find(|part| self.part(*part).bytes == bytes)
    }

    /// Where a file is downloaded from: the pinned revision, never a
    /// branch.
    pub fn url_of(&self, part: Part) -> String {
        format!("{DOWNLOAD_BASE}/{}/resolve/{}/{}", self.repository, self.revision, self.part(part).file)
    }

    /// Where the model file is downloaded from.
    pub fn url(&self) -> String {
        self.url_of(Part::Model)
    }

    /// The model's directory under `models` ([`MODELS_DIR`] on a machine).
    pub fn dir(&self, models: &Path) -> PathBuf {
        models.join(self.id)
    }

    /// One of the model's files.
    pub fn path_of(&self, part: Part, models: &Path) -> PathBuf {
        self.dir(models).join(self.part(part).file)
    }

    /// Its download until it is whole.
    pub fn partial_of(&self, part: Part, models: &Path) -> PathBuf {
        self.dir(models).join(format!("{}{PARTIAL_SUFFIX}", self.part(part).file))
    }

    /// Its verification record.
    pub fn verified_of(&self, part: Part, models: &Path) -> PathBuf {
        self.dir(models).join(match part {
            Part::Model => VERIFIED_FILE,
            Part::Images => VERIFIED_IMAGES_FILE,
        })
    }

    /// The model file.
    pub fn file_path(&self, models: &Path) -> PathBuf {
        self.path_of(Part::Model, models)
    }

    /// The model file's download until it is whole.
    pub fn partial_path(&self, models: &Path) -> PathBuf {
        self.partial_of(Part::Model, models)
    }

    /// The model file's verification record.
    pub fn verified_path(&self, models: &Path) -> PathBuf {
        self.verified_of(Part::Model, models)
    }

    /// The licence as a listing shows it: with the policy on its use, when
    /// the model comes with one.
    pub fn licence_words(&self) -> String {
        match self.use_policy {
            Some(policy) => format!("{}, with its maker's {}", self.licence, policy.name),
            None => self.licence.to_string(),
        }
    }

    /// A window this model can be given. The error is a sentence for the
    /// operator.
    pub fn context_ok(&self, context: u32) -> Result<u32, String> {
        if (SMALLEST_CONTEXT..=self.largest_context).contains(&context) {
            Ok(context)
        } else {
            Err(format!(
                "{context} is not a context window for {}: {SMALLEST_CONTEXT} to {} tokens",
                self.label, self.largest_context
            ))
        }
    }
}

/// The lines of a record that carry a setting, each as `(key, value, the
/// line as a refusal quotes it)`; a line without `=` refuses the record.
fn fields(text: &str) -> Result<Vec<(&str, &str, String)>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let shown: String = line.chars().take(SHOWN).collect();
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{shown}: not a line of the record"));
        };
        out.push((key.trim(), value.trim(), shown));
    }
    Ok(out)
}

/// Sets a field once: a second line for it refuses the record.
fn once<T>(slot: &mut Option<T>, value: T, shown: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{shown}: named twice"));
    }
    *slot = Some(value);
    Ok(())
}

/// Writes a record whole: a temporary file beside the target, synced, then
/// renamed over it, so a reader never sees half a record.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    // The file beside it carries the record's whole name, never its
    // extension replaced: a record named after a model (`qwen3.8-27b`) has
    // a dot in its name, and two such models would share one file.
    crate::whole::write(path, text.as_bytes())
}

/// A record's text, or `None` when there is no file.
fn read_record(path: &Path, what: &str) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{what} could not be read: {e}")),
    }
}

// ---------------------------------------------------------------------------
// The job lock: the updater takes it, anyone asks about it.

/// A lock over the whole of an open file, of the kind that belongs to the
/// open file and not to the process (`F_OFD_SETLK`): it goes when the file
/// is closed, however its holder ends, and whether one is held can be asked
/// without taking one (`F_OFD_GETLK`).
fn whole_file(kind: libc::c_int) -> libc::flock {
    // SAFETY: a struct of integers; zero is a valid value of each.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock
}

/// Take the models' job lock. `Some` is the lock, held until the file is
/// dropped; `None` when another job holds it. The directory is made when it
/// is not there.
pub fn job_lock(models: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    std::fs::create_dir_all(models)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(models.join(JOB_LOCK_FILE))?;
    let lock = whole_file(libc::F_WRLCK);
    // SAFETY: a valid descriptor and a lock description that lives for the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EAGAIN) | Some(libc::EACCES) => Ok(None),
        _ => Err(e),
    }
}

/// Whether a model job runs now: its lock is held. Nothing is taken to find
/// out, so a job that starts at the same moment is not refused for it.
pub fn job_running(models: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let Ok(file) = std::fs::File::open(models.join(JOB_LOCK_FILE)) else { return false };
    let mut lock = whole_file(libc::F_RDLCK);
    // SAFETY: a valid descriptor and a lock description the call writes into.
    let asked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut lock) };
    asked == 0 && lock.l_type != libc::F_UNLCK as libc::c_short
}

// ---------------------------------------------------------------------------
// The settings: the brain writes, embrad follows.

/// The model the operator asked to be kept loaded, and its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub model: &'static NativeModel,
    pub context: u32,
}

impl Wanted {
    /// The model with its own default window.
    pub fn new(model: &'static NativeModel) -> Self {
        Wanted { model, context: model.default_context }
    }
}

/// Parses the settings: the model wanted, or `None` when the record names
/// none. A record without a `context` line gives the model its default.
pub fn parse_settings(text: &str) -> Result<Option<Wanted>, String> {
    let (mut model, mut context) = (None, None);
    for (key, value, shown) in fields(text)? {
        match key {
            "model" => {
                let named = by_id(value).ok_or_else(|| format!("{shown}: {NOT_A_MODEL}"))?;
                once(&mut model, named, &shown)?;
            }
            "context" => {
                let tokens: u32 = value.parse().map_err(|_| format!("{shown}: not a number of tokens"))?;
                once(&mut context, tokens, &shown)?;
            }
            _ => return Err(format!("{shown}: not a setting this release knows")),
        }
    }
    match (model, context) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err("a context window without a model".to_string()),
        (Some(model), context) => {
            let context = model.context_ok(context.unwrap_or(model.default_context))?;
            Ok(Some(Wanted { model, context }))
        }
    }
}

/// The settings' text.
pub fn settings_text(wanted: Option<&Wanted>) -> String {
    let mut text = String::from(
        "# embraOS native model (experimental), written by /native. embrad follows a change within seconds.\n",
    );
    if let Some(wanted) = wanted {
        text.push_str(&format!("model={}\ncontext={}\n", wanted.model.id, wanted.context));
    }
    text
}

/// The settings on this machine: no file is no model wanted.
pub fn read_settings(path: &Path) -> Result<Option<Wanted>, String> {
    match read_record(path, "the native model's settings")? {
        Some(text) => parse_settings(&text),
        None => Ok(None),
    }
}

/// Writes the settings whole; `None` writes a record that names no model.
pub fn write_settings(path: &Path, wanted: Option<&Wanted>) -> std::io::Result<()> {
    write_whole(path, &settings_text(wanted))
}

// ---------------------------------------------------------------------------
// A model's terms: the brain writes the operator's acceptance; the updater,
// embrad and the web console read it, and each refuses the model without it.

/// The operator's acceptance, on this machine, of the terms a model comes
/// with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
    /// The policy's name.
    pub policy: String,
    /// The policy's own date the acceptance is of ([`UsePolicy::reviewed`]).
    pub reviewed: String,
    /// When it was given, in seconds since 1970.
    pub at: u64,
    /// Where it was given, in a word of the surface that took it: the brain
    /// writes `command`, `question` or `wizard`.
    pub by: String,
}

/// A value an acceptance's line carries: printable ASCII on one line, with
/// no blank at either end.
fn terms_value_ok(text: &str) -> bool {
    !text.is_empty() && text.len() <= SHOWN && text.trim() == text && text.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

impl Accepted {
    /// The record's text.
    pub fn to_text(&self) -> String {
        format!("policy={}\nreviewed={}\nat={}\nby={}\n", self.policy, self.reviewed, self.at, self.by)
    }
}

/// Parses an acceptance: its four fields, each once.
pub fn parse_accepted(text: &str) -> Result<Accepted, String> {
    let (mut policy, mut reviewed, mut at, mut by) = (None, None, None, None);
    for (key, value, shown) in fields(text)? {
        match key {
            "policy" | "reviewed" | "by" if !terms_value_ok(value) => return Err(format!("{shown}: not a value of the record")),
            "policy" => once(&mut policy, value.to_string(), &shown)?,
            "reviewed" => once(&mut reviewed, value.to_string(), &shown)?,
            "by" => once(&mut by, value.to_string(), &shown)?,
            "at" => once(&mut at, value.parse::<u64>().map_err(|_| format!("{shown}: not a time"))?, &shown)?,
            _ => return Err(format!("{shown}: not a field this release knows")),
        }
    }
    match (policy, reviewed, at, by) {
        (Some(policy), Some(reviewed), Some(at), Some(by)) => Ok(Accepted { policy, reviewed, at, by }),
        _ => Err("the record lacks one of policy, reviewed, at and by".to_string()),
    }
}

/// What [`Terms::Open`] says when the machine holds no record at all: the
/// ordinary case, which a surface need not explain further.
pub const NO_ACCEPTANCE: &str = "no acceptance is recorded";

/// How a model's terms stand on a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terms {
    /// The model comes with its licence alone: there is nothing to accept.
    None,
    /// Its maker's policy is accepted here, as the catalogue read it.
    Accepted(Accepted),
    /// Its policy is not accepted here. The sentence says how the record
    /// stands: none, one of another date of the policy, or one that is not
    /// valid.
    Open(String),
}

/// Where the acceptances are kept on a machine whose settings are at
/// `settings`: in a directory beside them ([`TERMS_DIR`] in the OS).
pub fn terms_dir(settings: &Path) -> PathBuf {
    settings.parent().unwrap_or(Path::new(SETTINGS_DIR)).join(TERMS_SUBDIR)
}

/// A model's acceptance record in that directory.
pub fn terms_path(terms: &Path, model: &NativeModel) -> PathBuf {
    terms.join(model.id)
}

/// How `model`'s terms stand in the directory `terms`. A record counts when
/// it is of the model's policy at the date the catalogue read it: a policy
/// read anew is accepted anew.
pub fn terms_of(model: &NativeModel, terms: &Path) -> Terms {
    let Some(policy) = model.use_policy else { return Terms::None };
    let record = match read_record(&terms_path(terms, model), "the acceptance of the model's terms") {
        Ok(Some(text)) => parse_accepted(&text),
        Ok(None) => return Terms::Open(NO_ACCEPTANCE.to_string()),
        Err(reason) => Err(reason),
    };
    match record {
        Ok(accepted) if accepted.policy == policy.name && accepted.reviewed == policy.reviewed => Terms::Accepted(accepted),
        Ok(accepted) => Terms::Open(format!(
            "the acceptance recorded is of the {} of {}, and this release read the {} of {}",
            accepted.policy, accepted.reviewed, policy.name, policy.reviewed
        )),
        Err(reason) => Terms::Open(format!("the acceptance's record is not valid ({reason})")),
    }
}

/// Whether nothing stands between `model` and its use on this machine as
/// far as its terms go: it has none of its own, or they are accepted.
pub fn terms_settled(model: &NativeModel, terms: &Path) -> bool {
    !matches!(terms_of(model, terms), Terms::Open(_))
}

/// Record the operator's acceptance of `model`'s terms, given at `at`
/// (seconds since 1970) on the surface `by`: a word that would not stand in
/// a record's line is written as `unnamed`. `None` for a model that comes
/// with its licence alone: nothing is written.
pub fn accept_terms(model: &NativeModel, terms: &Path, at: u64, by: &str) -> std::io::Result<Option<Accepted>> {
    let Some(policy) = model.use_policy else { return Ok(None) };
    let by = if terms_value_ok(by) { by } else { "unnamed" };
    let accepted = Accepted { policy: policy.name.to_string(), reviewed: policy.reviewed.to_string(), at, by: by.to_string() };
    write_whole(&terms_path(terms, model), &accepted.to_text())?;
    Ok(Some(accepted))
}

/// What every surface says of a model whose terms are not accepted on the
/// machine, after its own first words: whose policy it is, and the two
/// commands. `None` for a model that comes with its licence alone.
pub fn terms_open_words(model: &NativeModel) -> Option<String> {
    let policy = model.use_policy?;
    Some(format!(
        "{} comes with its maker's {}, which is not accepted on this machine: /native terms {} shows it, and /native accept {} accepts it",
        model.id, policy.name, model.id, model.id
    ))
}

// ---------------------------------------------------------------------------
// The backend: which of the directory's files the loader takes.

/// Whether a backend's name is one the status carries: what stands between
/// the prefix and the suffix of a backend's file, in letters, digits, dots,
/// underscores and hyphens.
pub fn backend_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= BACKEND_NAME_MAX
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The backend a file is by its path: `haswell` of
/// `/usr/lib/llama-cpp/libggml-cpu-haswell.so`. `None` for a path that is
/// not a backend's file in [`BACKEND_DIR`].
pub fn backend_of_file(path: &str) -> Option<&str> {
    let path = Path::new(path);
    if path.parent() != Some(Path::new(BACKEND_DIR)) {
        return None;
    }
    let name = path.file_name()?.to_str()?.strip_prefix(BACKEND_FILE_PREFIX)?.strip_suffix(BACKEND_FILE_SUFFIX)?;
    backend_name_ok(name).then_some(name)
}

/// The backend the program's answer to [`BACKEND_QUESTION`] names: the file
/// of the loader's line. `None` when no line of the answer is the loader's,
/// or the file it names is no backend of the directory.
pub fn backend_of_answer(answer: &str) -> Option<&str> {
    answer.lines().find_map(|line| {
        let (_, path) = line.split_once(BACKEND_LOADED)?;
        backend_of_file(path.trim())
    })
}

/// Whether the program's answer to [`BACKEND_QUESTION`] has its list of
/// devices: the list's head. A program that was ended, or that ended before
/// it came to its list, has answered nothing about its GPUs, which is
/// another thing than a list with none on it.
pub fn answer_has_the_list(answer: &str) -> bool {
    answer.lines().any(|line| line.trim_end_matches('\r').trim_end() == DEVICES_HEAD)
}

/// A GPU the model server can run a model on, as its program lists it
/// (`  Vulkan0: AMD Radeon 8060S Graphics (RADV GFX1151) (98304 MiB, 97012 MiB free)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// llama.cpp's name for it, which `--device` takes: `CUDA0`, `Vulkan0`.
    pub name: String,
    /// What its driver calls it.
    pub description: String,
    pub total_mib: u64,
    pub free_mib: u64,
    /// It shares the machine's memory (the Vulkan backend's `uma: 1`): the
    /// GPU of an AMD or Intel processor. CUDA's are cards of their own.
    pub unified: bool,
}

/// The devices of the program's answer to [`BACKEND_QUESTION`]: the lines of
/// its `Available devices:` block (`  <name>: <description> (<total> MiB,
/// <free> MiB free)`), each marked unified when the Vulkan backend's own
/// line for it says so (`ggml_vulkan: <i> = <description> (<driver>) | uma:
/// 1 | ...`, the device `Vulkan<i>`). Nothing when the block says `(none)`.
/// The program's two streams share the answer, so a log line may stand
/// inside the block: a line that is not one of the block's is passed over.
pub fn devices_of_answer(answer: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    let mut block = false;
    for line in answer.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim_end() == DEVICES_HEAD {
            block = true;
            continue;
        }
        let Some(rest) = line.strip_prefix("  ").filter(|_| block) else { continue };
        let parsed = (|| {
            let (name, rest) = rest.split_once(": ")?;
            let (description, memory) = rest.rsplit_once(" (")?;
            let (total, free) = memory.strip_suffix(" MiB free)")?.split_once(" MiB, ")?;
            let ok = device_name_ok(name);
            ok.then(|| Device { name: name.to_string(), description: description.to_string(), total_mib: total.trim().parse().unwrap_or(0), free_mib: free.trim().parse().unwrap_or(0), unified: false })
        })();
        devices.extend(parsed);
    }
    for line in answer.lines() {
        let Some((_, rest)) = line.split_once("ggml_vulkan: ") else { continue };
        let Some((index, rest)) = rest.split_once(" = ") else { continue };
        let Ok(index) = index.trim().parse::<u32>() else { continue };
        let unified = rest.split(" | ").any(|field| field.trim() == "uma: 1");
        if let Some(device) = devices.iter_mut().find(|d| d.name == format!("Vulkan{index}")) {
            device.unified = unified;
        }
    }
    devices
}

/// What the model server keeps free of a GPU's memory when it fits a model
/// and its window into it (`--fit-target`, MiB): the server takes fewer of
/// the model's layers onto the GPU, and runs the rest on the processor,
/// rather than fill the GPU's memory to its end.
pub const FIT_TARGET_MIB: u64 = 1024;

/// What Mesa's Venus driver puts in front of the host GPU's own name: the
/// Vulkan device of a virtual machine's virtio-gpu, run by the host's GPU
/// (`Virtio-GPU Venus (NVIDIA GeForce RTX 3080 Ti)`). The image check holds
/// the image's driver to the words (`assert_mesa_runtime`).
pub const VENUS_DEVICE_PREFIX: &str = "Virtio-GPU Venus (";

impl Device {
    /// The device is the host's GPU behind a virtual machine's own card.
    pub fn through_the_hypervisor(&self) -> bool {
        self.name.starts_with("Vulkan") && self.description.starts_with(VENUS_DEVICE_PREFIX)
    }
}

/// A device's name as llama.cpp gives it (`CUDA0`, `Vulkan1`): letters and
/// digits, short.
pub fn device_name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= BACKEND_NAME_MAX && name.chars().all(|c| c.is_ascii_alphanumeric())
}

/// The GPU a model runs on: CUDA's first, then a Vulkan device that is a
/// card of its own, then one that shares the machine's memory, then the
/// host's GPU behind a virtual machine's own card
/// ([`Device::through_the_hypervisor`]), in the same order: a card handed to
/// the virtual machine whole comes before the one the hypervisor shares.
/// `None`, the processor, when there is none.
pub fn chosen_device(devices: &[Device]) -> Option<&Device> {
    let vulkan = |d: &&Device| d.name.starts_with("Vulkan");
    let own = |d: &&Device| vulkan(d) && !d.through_the_hypervisor();
    devices
        .iter()
        .find(|d| d.name.starts_with("CUDA"))
        .or_else(|| devices.iter().filter(own).find(|d| !d.unified))
        .or_else(|| devices.iter().find(own))
        .or_else(|| devices.iter().filter(vulkan).find(|d| !d.unified))
        .or_else(|| devices.iter().find(vulkan))
}

// ---------------------------------------------------------------------------
// The status: embrad writes, the brain reads.

/// What became of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// No model is asked for; no server runs.
    Off,
    /// The kernel line switched native models off (`embra.native=0`).
    Disabled,
    /// A model is asked for and cannot be run: its file is not installed, or
    /// changed since it was checked, or the settings were refused. The
    /// reason says which.
    Unavailable,
    /// A model is asked for and its server is about to start: embrad asks
    /// the server's program which GPU it can run the model on, once a boot,
    /// and starts the server when it has the answer, a look or two later.
    Starting,
    /// The server runs and is reading the model.
    Loading,
    /// The server answers.
    Ready,
    /// The server ended again and again before it answered; nothing more is
    /// tried until the settings change.
    Halted,
}

impl ServiceState {
    pub const ALL: [ServiceState; 7] = [
        ServiceState::Off,
        ServiceState::Disabled,
        ServiceState::Unavailable,
        ServiceState::Starting,
        ServiceState::Loading,
        ServiceState::Ready,
        ServiceState::Halted,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ServiceState::Off => "off",
            ServiceState::Disabled => "disabled",
            ServiceState::Unavailable => "unavailable",
            ServiceState::Starting => "starting",
            ServiceState::Loading => "loading",
            ServiceState::Ready => "ready",
            ServiceState::Halted => "halted",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == text)
    }

    /// Whether a server process stands behind the state.
    pub fn runs(self) -> bool {
        match self {
            ServiceState::Loading | ServiceState::Ready => true,
            ServiceState::Off | ServiceState::Disabled | ServiceState::Unavailable | ServiceState::Starting | ServiceState::Halted => false,
        }
    }
}

/// What embrad says of the model server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: ServiceState,
    /// The model the state is about, when the settings name one.
    pub model: Option<&'static NativeModel>,
    /// Its window.
    pub context: Option<u32>,
    /// The server's process, while one runs.
    pub pid: Option<u32>,
    /// When the state began, in seconds since the machine booted
    /// ([`uptime_secs`]): a clock that does not jump when the time is set.
    pub since: u64,
    /// How often the server ended since the settings last changed.
    pub exits: u32,
    /// Whether the server was started with the model's image file: with it
    /// the model reads images, without it text alone.
    pub images: bool,
    /// The CPU backend the server's loader takes on this processor
    /// ([`backend_of_answer`]), while a server runs and once embrad has the
    /// program's answer. `None` until then, and when the program named none.
    pub backend: Option<String>,
    /// The GPU the server runs the model on ([`chosen_device`]), while a
    /// server runs; `None` on the processor.
    pub device: Option<Device>,
    /// One line for the operator: why the model cannot be run, or how the
    /// server's last run ended. Empty when there is nothing to say.
    pub reason: String,
}

impl Status {
    /// A state with nothing else to say about it.
    pub fn of(state: ServiceState, since: u64) -> Self {
        Status { state, model: None, context: None, pid: None, since, exits: 0, images: false, backend: None, device: None, reason: String::new() }
    }

    /// The record's text. The reason is kept to one line.
    pub fn to_text(&self) -> String {
        let mut text = format!("state={}\n", self.state.as_str());
        if let Some(model) = self.model {
            text.push_str(&format!("model={}\n", model.id));
        }
        if let Some(context) = self.context {
            text.push_str(&format!("context={context}\n"));
        }
        if let Some(pid) = self.pid {
            text.push_str(&format!("pid={pid}\n"));
        }
        text.push_str(&format!("since={}\nexits={}\n", self.since, self.exits));
        if self.images {
            text.push_str("images=yes\n");
        }
        if let Some(backend) = self.backend.as_deref().filter(|name| backend_name_ok(name)) {
            text.push_str(&format!("backend={backend}\n"));
        }
        if let Some(device) = self.device.as_ref().filter(|d| device_name_ok(&d.name)) {
            text.push_str(&format!(
                "device={}\ndevice_name={}\ndevice_mib={}\ndevice_shared={}\n",
                device.name,
                one_line(&device.description),
                device.total_mib,
                if device.unified { "yes" } else { "no" }
            ));
        }
        let reason = one_line(&self.reason);
        if !reason.is_empty() {
            text.push_str(&format!("reason={reason}\n"));
        }
        text
    }
}

/// A reason as the record carries it: one line, [`REASON_MAX`] characters at
/// most.
pub fn one_line(reason: &str) -> String {
    let flat: String = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(REASON_MAX).collect()
}

/// Parses the status. A state with a server behind it names its model, its
/// window and its process.
pub fn parse_status(text: &str) -> Result<Status, String> {
    let (mut state, mut model, mut context, mut pid) = (None, None, None, None);
    let (mut since, mut exits, mut reason, mut images, mut backend) = (None, None, None, None, None);
    let (mut device, mut device_name, mut device_mib, mut device_shared) = (None, None, None, None);
    for (key, value, shown) in fields(text)? {
        match key {
            "images" => once(
                &mut images,
                match value {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(format!("{shown}: yes or no")),
                },
                &shown,
            )?,
            "state" => once(&mut state, ServiceState::parse(value).ok_or_else(|| format!("{shown}: not a state"))?, &shown)?,
            "model" => once(&mut model, by_id(value).ok_or_else(|| format!("{shown}: {NOT_A_MODEL}"))?, &shown)?,
            "context" => once(&mut context, value.parse::<u32>().map_err(|_| format!("{shown}: not a number of tokens"))?, &shown)?,
            "pid" => once(
                &mut pid,
                value.parse::<u32>().ok().filter(|p| *p > 0).ok_or_else(|| format!("{shown}: not a process"))?,
                &shown,
            )?,
            "since" => once(&mut since, value.parse::<u64>().map_err(|_| format!("{shown}: not a number of seconds"))?, &shown)?,
            "exits" => once(&mut exits, value.parse::<u32>().map_err(|_| format!("{shown}: not a count"))?, &shown)?,
            "reason" => once(&mut reason, one_line(value), &shown)?,
            "backend" => {
                if !backend_name_ok(value) {
                    return Err(format!("{shown}: not a backend's name"));
                }
                once(&mut backend, value.to_string(), &shown)?
            }
            "device" => {
                if !device_name_ok(value) {
                    return Err(format!("{shown}: not a device's name"));
                }
                once(&mut device, value.to_string(), &shown)?
            }
            "device_name" => once(&mut device_name, one_line(value), &shown)?,
            "device_mib" => once(&mut device_mib, value.parse::<u64>().map_err(|_| format!("{shown}: not a number of MiB"))?, &shown)?,
            "device_shared" => once(
                &mut device_shared,
                match value {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(format!("{shown}: yes or no")),
                },
                &shown,
            )?,
            _ => return Err(format!("{shown}: not a field this release knows")),
        }
    }
    let state = state.ok_or("the status names no state")?;
    if state.runs() && (model.is_none() || context.is_none() || pid.is_none()) {
        return Err(format!("the status is {} without a model, a window and a process", state.as_str()));
    }
    Ok(Status {
        state,
        model,
        context,
        pid,
        since: since.unwrap_or(0),
        exits: exits.unwrap_or(0),
        images: images.unwrap_or(false),
        backend,
        device: device.map(|name| Device {
            name,
            description: device_name.unwrap_or_default(),
            total_mib: device_mib.unwrap_or(0),
            free_mib: 0,
            unified: device_shared.unwrap_or(false),
        }),
        reason: reason.unwrap_or_default(),
    })
}

/// The status on this machine; `None` when embrad has written none.
pub fn read_status(path: &Path) -> Result<Option<Status>, String> {
    match read_record(path, "the native model's status")? {
        Some(text) => parse_status(&text).map(Some),
        None => Ok(None),
    }
}

/// Writes the status whole.
pub fn write_status(path: &Path, status: &Status) -> std::io::Result<()> {
    write_whole(path, &status.to_text())
}

/// Seconds since the machine booted, the clock of a status's `since`. 0 where
/// the kernel does not say.
pub fn uptime_secs() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split(['.', ' ']).next().and_then(|secs| secs.trim().parse().ok()))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// The verification record: the updater writes, embrad reads.

/// What the updater recorded when it had hashed a model file: the file as it
/// was then. A start compares the file's size and time with it and hashes
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    /// The file's name.
    pub file: String,
    /// Its size.
    pub bytes: u64,
    /// Its sha256, lower-case hex.
    pub sha256: String,
    /// Its modification time when it was hashed: seconds and nanoseconds.
    pub mtime: (i64, i64),
}

fn sha256_ok(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A file's name and nothing more: no directory, no parent.
fn file_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && name.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
}

impl Verified {
    /// The record of a catalogue file whose hash was just found right:
    /// `meta` is the file's own.
    pub fn of_part(model: &NativeModel, part: Part, meta: &std::fs::Metadata) -> Self {
        let file = model.part(part);
        Verified {
            file: file.file.to_string(),
            bytes: meta.len(),
            sha256: file.sha256.to_string(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        }
    }

    /// The record of the model file.
    pub fn of(model: &NativeModel, meta: &std::fs::Metadata) -> Self {
        Self::of_part(model, Part::Model, meta)
    }

    /// The record's text.
    pub fn to_text(&self) -> String {
        format!(
            "file={}\nbytes={}\nsha256={}\nmtime={}.{:09}\n",
            self.file, self.bytes, self.sha256, self.mtime.0, self.mtime.1
        )
    }

    /// Whether the record is of this catalogue file.
    fn names(&self, file: &CatalogueFile) -> bool {
        self.file == file.file && self.bytes == file.bytes && self.sha256 == file.sha256
    }
}

/// Parses a verification record: its four fields, each once.
pub fn parse_verified(text: &str) -> Result<Verified, String> {
    let (mut file, mut bytes, mut sha256, mut mtime) = (None, None, None, None);
    for (key, value, shown) in fields(text)? {
        match key {
            "file" if file_name_ok(value) => once(&mut file, value.to_string(), &shown)?,
            "file" => return Err(format!("{shown}: not a file's name")),
            "bytes" => once(&mut bytes, value.parse::<u64>().map_err(|_| format!("{shown}: not a size"))?, &shown)?,
            "sha256" if sha256_ok(value) => once(&mut sha256, value.to_string(), &shown)?,
            "sha256" => return Err(format!("{shown}: not a sha256")),
            "mtime" => {
                let time = value
                    .split_once('.')
                    .and_then(|(secs, nanos)| {
                        let nanos_ok = nanos.len() == 9 && nanos.bytes().all(|b| b.is_ascii_digit());
                        Some((secs.parse::<i64>().ok()?, nanos_ok.then(|| nanos.parse::<i64>().ok())??))
                    })
                    .ok_or_else(|| format!("{shown}: not a time"))?;
                once(&mut mtime, time, &shown)?;
            }
            _ => return Err(format!("{shown}: not a field this release knows")),
        }
    }
    match (file, bytes, sha256, mtime) {
        (Some(file), Some(bytes), Some(sha256), Some(mtime)) => Ok(Verified { file, bytes, sha256, mtime }),
        _ => Err("the record lacks one of file, bytes, sha256 and mtime".to_string()),
    }
}

/// Writes a model's verification record whole.
pub fn write_verified(path: &Path, verified: &Verified) -> std::io::Result<()> {
    write_whole(path, &verified.to_text())
}

/// How a model's file stands on a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Installed {
    /// No file.
    No,
    /// A download that stopped: so many bytes of it are there.
    Partial(u64),
    /// A file is there that no valid record vouches for; the sentence says
    /// why. Hashing it again settles it.
    Unverified(String),
    /// The catalogue's file, hashed, and unchanged since.
    Verified,
}

/// How `model`'s file stands under `models`: what is there, and whether the
/// record beside it still describes it. Nothing is hashed.
pub fn installed(model: &NativeModel, models: &Path) -> Installed {
    installed_part(model, Part::Model, models)
}

/// The same of either of the model's files.
pub fn installed_part(model: &NativeModel, part: Part, models: &Path) -> Installed {
    let meta = match std::fs::metadata(model.path_of(part, models)) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match std::fs::metadata(model.partial_of(part, models)) {
                Ok(partial) if partial.is_file() => Installed::Partial(partial.len()),
                _ => Installed::No,
            };
        }
        Err(e) => return Installed::Unverified(format!("the file cannot be read: {e}")),
    };
    if !meta.is_file() {
        return Installed::Unverified("what stands in the file's place is not a file".to_string());
    }
    let record = match read_record(&model.verified_of(part, models), "the verification record") {
        Ok(Some(text)) => parse_verified(&text),
        Ok(None) => return Installed::Unverified("the file was never checked".to_string()),
        Err(reason) => Err(reason),
    };
    let record = match record {
        Ok(record) => record,
        Err(reason) => return Installed::Unverified(format!("the verification record is not valid ({reason})")),
    };
    if !record.names(&model.part(part)) {
        return Installed::Unverified("the file was checked as another release's file".to_string());
    }
    if meta.len() != record.bytes || (meta.mtime(), meta.mtime_nsec()) != record.mtime {
        return Installed::Unverified("the file changed since it was checked".to_string());
    }
    Installed::Verified
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str, len: usize) -> bool {
        text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    /// The memory figures are the measured ones at the three windows that
    /// were measured, and the growth is the server's own limits.
    #[test]
    fn a_models_memory_is_the_measured_line_and_its_growth_the_servers_limits() {
        let big = by_id("qwen3.8-27b").unwrap();
        // The 27B, measured in use: 17,586, 19,636 and 23,735 MiB.
        assert_eq!([32_768, 65_536, 131_072].map(|window| big.loaded_mib(window, false)), [17_586, 19_636, 23_736]);
        // With the image file at the default window: 20,525 MiB, as measured.
        assert_eq!(big.loaded_mib(DEFAULT_CONTEXT, true), 20_525);
        // A smaller window takes less, down to the smallest.
        assert_eq!((big.loaded_mib(4_096, false), big.loaded_mib(SMALLEST_CONTEXT, false)), (15_793, 15_601));
        // The cache's limit follows the window, and a started 1,024 tokens
        // count whole: a recurrent state of 150 MiB a checkpoint, and 64 MiB
        // of attention cache for every 1,024 tokens.
        assert_eq!([4_096, 65_536, 262_144].map(|window| big.cache_mib(window)), [5_211, 9_111, 21_591]);
        assert_eq!(big.cache_mib(1_025), big.cache_mib(2_048));
        assert_eq!(big.cache_mib(65_536), 151 + 32 * 150 + 64 * 65);
        assert_eq!(big.growth_mib(DEFAULT_CONTEXT, false), 32 * 150 + 9_111);
        assert_eq!(big.growth_mib(DEFAULT_CONTEXT, true), 32 * 150 + 9_111 + 587);
        // Inkling 2 Mini, a mixture of experts: its own memory, measured
        // (10,473, 11,499 and 13,550 MiB), and the 7,414 MiB of its file it
        // reads in place once every expert was read. Its window's part is
        // half the 27B's, and its image file adds 614 MiB.
        let inkling = by_id("inkling-2-mini").unwrap();
        assert_eq!([32_768, 65_536, 131_072].map(|window| inkling.loaded_mib(window, false)), [17_887, 18_912, 20_962]);
        assert_eq!(inkling.loaded_mib(DEFAULT_CONTEXT, true), 19_526);
        // Less than the 27B at every window, though its file is the larger.
        assert!(inkling.loaded_mib(DEFAULT_CONTEXT, false) < big.loaded_mib(DEFAULT_CONTEXT, false) && inkling.bytes > big.bytes);
        // A position it keeps is its recurrent state and the caches of the
        // layers that attend to a window of 1,024 tokens (163.67 MiB), and
        // a kept prompt 32 MiB for every 1,024 tokens.
        assert_eq!(inkling.cache_mib(65_536), 165 + 32 * 164 + 64 * 32);
        assert_eq!(inkling.cache_mib(65_536), 7_461);
        assert_eq!(inkling.growth_mib(DEFAULT_CONTEXT, true), 32 * 164 + 7_461 + 154);
        // Qwen4 35B-A3B, a mixture of experts with a table of n-gram
        // embeddings beside them: its own memory, measured (16,063, 16,860
        // and 18,461 MiB: 800 MiB for every 32,768 tokens of window, which
        // is the two attention caches the server says it allocates), and
        // the 5,558 MiB of its file it had read after 48 answers. Its image
        // file adds 863 MiB.
        let qwen4 = by_id("qwen4-35b-a3b").unwrap();
        assert_eq!([32_768, 65_536, 131_072].map(|window| qwen4.loaded_mib(window, false)), [21_621, 22_421, 24_021]);
        assert_eq!(qwen4.loaded_mib(DEFAULT_CONTEXT, true), 23_284);
        // A position it keeps is its recurrent state (63.09 MiB), and a
        // kept prompt 25.05 MiB for every 1,024 tokens.
        assert_eq!(qwen4.cache_mib(65_536), 65 + 32 * 64 + 64 * 26);
        assert_eq!(qwen4.cache_mib(65_536), 3_777);
        assert_eq!(qwen4.growth_mib(DEFAULT_CONTEXT, true), 32 * 64 + 3_777 + 323);
        // The 27B at BF16, of which the server copies nothing: its own
        // memory and the 48,900 MiB of its file it reads at every token,
        // measured in use: 51,217, 53,266 and 57,360 MiB, and 54,157 with
        // its image file at the default window.
        let bf16 = by_id("qwen3.8-27b-bf16").unwrap();
        assert_eq!([32_768, 65_536, 131_072].map(|window| bf16.loaded_mib(window, false)), [51_217, 53_265, 57_361]);
        assert_eq!(bf16.loaded_mib(DEFAULT_CONTEXT, true), 54_156);
        // What the server keeps of a prompt is the other build's: the format
        // of the weights changes neither the recurrent state nor the cache.
        assert_eq!(bf16.cache_mib(65_536), big.cache_mib(65_536));
        assert_eq!(bf16.growth_mib(DEFAULT_CONTEXT, true), 32 * 150 + 9_111 + 380);
        // Ternary Bonsai 2.5 27B, whose Q2_0 weights the server multiplies
        // where they lie in the file: its own memory and the 6,985 MiB of
        // its file it reads, measured in use: 9,311, 11,360 and 15,454 MiB,
        // and 11,986 with its image file at the default window. It is
        // Qwen3.8 27B's architecture, and what the server keeps of a prompt
        // is the 27B's: a recurrent state of 149.6 MiB and 64 MiB for every
        // 1,024 tokens, as the server said it of prompts of 22, 183 and
        // 3,090 tokens.
        let bonsai = by_id("bonsai-2.5-27b").unwrap();
        assert_eq!([32_768, 65_536, 131_072].map(|window| bonsai.loaded_mib(window, false)), [9_311, 11_360, 15_458]);
        assert_eq!(bonsai.loaded_mib(DEFAULT_CONTEXT, true), 11_986);
        assert_eq!(bonsai.cache_mib(65_536), big.cache_mib(65_536));
        assert_eq!(bonsai.growth_mib(DEFAULT_CONTEXT, true), 32 * 150 + 9_111 + 314);
        // Muse Glimmer 1.5 30B, a dense model of which 13 layers in 52 keep
        // every token: Meta's Q4_K file, measured in use: 14,941, 15,358 and
        // 16,193 MiB, and 16,957 with its image file at the default window.
        // A position it keeps is the caches of the 39 layers that attend to
        // a window of 2,048 tokens (78.02 MiB), and a kept prompt 13 MiB for
        // every 1,024 tokens.
        let glimmer = by_id("muse-glimmer-1.5-30b").unwrap();
        assert_eq!([32_768, 65_536, 131_072].map(|window| glimmer.loaded_mib(window, false)), [14_941, 15_358, 16_192]);
        assert_eq!(glimmer.loaded_mib(DEFAULT_CONTEXT, true), 16_957);
        assert_eq!(glimmer.cache_mib(65_536), 79 + 32 * 78 + 64 * 13);
        assert_eq!(glimmer.cache_mib(65_536), 3_407);
        assert_eq!(glimmer.growth_mib(DEFAULT_CONTEXT, true), 32 * 78 + 3_407 + 495);
        // The same model at BF16, of which the server copies nothing:
        // measured in use 51,278 and 51,694 MiB, and 55,380 with its image
        // file at the default window. What it keeps of a prompt is the
        // other file's.
        let glimmer_bf16 = by_id("muse-glimmer-1.5-30b-bf16").unwrap();
        assert_eq!([32_768, 65_536].map(|window| glimmer_bf16.loaded_mib(window, false)), [51_278, 51_694]);
        assert_eq!(glimmer_bf16.loaded_mib(DEFAULT_CONTEXT, true), 55_380);
        assert_eq!(glimmer_bf16.cache_mib(65_536), glimmer.cache_mib(65_536));
        // Its largest window, 1,048,576 tokens, takes 12,927 MiB more than
        // one of 32,768: thirty-one times the 417 of the line.
        assert_eq!(glimmer.loaded_mib(1_048_576, false) - glimmer.loaded_mib(32_768, false), 12_927);
        for model in &CATALOGUE {
            // A model takes more than its file, since the server copies the
            // larger part of the weights; Ternary Bonsai 2.5 27B, of whose
            // Q2_0 file it copies nothing, since its caches at a window of
            // 32,768 (2,326 MiB of its own) are more than the part of its
            // file it does not read (its block for drafting, and the rows of
            // its token embeddings a text does not use). Two take less. 13,428 MiB of Qwen4
            // 35B-A3B's file are its table of n-gram embeddings, of which a
            // text reads the rows it needs. The server reads a file at BF16
            // where it lies, all of it but its table of token embeddings
            // (2,425 MiB for the 27B, a row a token) and its block for
            // drafting (810 MiB, not read).
            // Muse Glimmer 1.5 30B takes less than either of its files: its
            // caches at that window are small (514 MiB), and the server
            // reads its table of token embeddings where it lies, a row a
            // token (721 MiB of the Q4_K file, 2,565 MiB of the BF16 one).
            let file = model.bytes / (1024 * 1024);
            let takes = u64::from(model.memory.at_32768);
            let unread = match (model.family, model.quantisation) {
                (Family::Qwen4, _) => 13_428,
                (Family::Glimmer15, "BF16") => 2_565,
                (Family::Glimmer15, _) => 721,
                (_, "BF16") => 2_425 + 810,
                _ => 0,
            };
            if unread > 0 {
                assert!(file - unread < takes && takes < file, "{}: less than its file, by less than what it does not read", model.id);
            } else {
                assert!(takes > file, "{}: more than its file", model.id);
            }
            assert!(model.loaded_mib(model.largest_context, true) > model.loaded_mib(model.default_context, true));
        }
    }

    /// The web console tells which model's which file an upload is by its
    /// size alone (two image files may have one name), so no two files of
    /// the catalogue have one size.
    #[test]
    fn no_two_files_of_the_catalogue_have_one_size() {
        let mut sizes: Vec<u64> = CATALOGUE.iter().flat_map(|model| Part::ALL.into_iter().map(|part| model.part(part).bytes)).collect();
        assert_eq!(sizes.len(), CATALOGUE.len() * 2);
        sizes.sort_unstable();
        sizes.dedup();
        assert_eq!(sizes.len(), CATALOGUE.len() * 2, "two files of the catalogue have one size");
    }

    /// Qwen3.8 27B is in the catalogue twice, at Q4_K_M and at BF16, and Muse
    /// Glimmer 1.5 30B at Q4_K and at BF16. Two
    /// entries of one model differ in their files and in what follows from
    /// them (the label the operator reads, the repository, the memory), and
    /// in nothing the model is: its name, its maker, its family, its windows,
    /// its licence, its block for drafting. The wizard shows labels alone,
    /// so no two entries have one.
    #[test]
    fn two_entries_of_one_model_differ_in_their_files_alone() {
        let mut labels: Vec<&str> = CATALOGUE.iter().map(|model| model.label).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), CATALOGUE.len(), "two entries have one label");
        let pairs: Vec<(&NativeModel, &NativeModel)> =
            CATALOGUE.iter().flat_map(|a| CATALOGUE.iter().map(move |b| (a, b))).filter(|(a, b)| a.id < b.id && a.name == b.name).collect();
        assert_eq!(
            pairs.iter().map(|(a, b)| (a.id, b.id)).collect::<Vec<_>>(),
            [("qwen3.8-27b", "qwen3.8-27b-bf16"), ("muse-glimmer-1.5-30b", "muse-glimmer-1.5-30b-bf16")]
        );
        for (a, b) in pairs {
            let model = |m: &NativeModel| (m.maker, m.family, m.licence, m.use_policy, m.default_context, m.largest_context, m.image_tokens, m.drafts);
            assert_eq!(model(a), model(b), "{} and {}", a.id, b.id);
            assert_ne!((a.quantisation, a.file, a.repository), (b.quantisation, b.file, b.repository));
            // A checkpoint and a kept prompt are the model's state, whatever
            // its weights are stored as.
            assert_eq!((a.memory.checkpoint, a.memory.state_per_1024), (b.memory.checkpoint, b.memory.state_per_1024));
        }
    }

    /// A directory under the models' that no model of the catalogue has is
    /// what a release with other models left: it is listed by its name, and
    /// nothing else under the directory is (a model of the catalogue, the
    /// job's lock and any other file, a link, a name no id could be).
    #[test]
    fn the_directories_no_model_of_the_catalogue_has_are_listed_by_their_names() {
        let dir = std::env::temp_dir().join(format!("embra-native-others-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(others(&dir), Vec::<String>::new(), "no models' directory, nothing listed");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(others(&dir), Vec::<String>::new());
        for name in ["qwen3.5-9b", "qwen3.5-4b", CATALOGUE[0].id, "Not-An-Id", ".staging", "with space", "under_score"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("a-file"), b"x").unwrap();
        std::fs::write(dir.join(JOB_LOCK_FILE), b"").unwrap();
        std::os::unix::fs::symlink(dir.join("qwen3.5-4b"), dir.join("a-link")).unwrap();
        assert_eq!(others(&dir), ["qwen3.5-4b", "qwen3.5-9b"]);
        for (name, shaped) in [
            ("qwen3.5-4b", true), ("a", true), ("7b", true), ("", false), (".", false), ("..", false), (".lock", false), ("-x", false),
            ("a/b", false), ("A", false), ("a b", false), ("a_b", false), ("a\n", false),
        ] {
            assert_eq!(id_shaped(name), shaped, "{name:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_catalogue_pins_two_files_of_one_revision_per_model() {
        let ids: Vec<&str> = CATALOGUE.iter().map(|m| m.id).collect();
        assert_eq!(
            ids,
            ["qwen3.8-27b", "qwen3.8-27b-bf16", "inkling-2-mini", "qwen4-35b-a3b", "bonsai-2.5-27b", "muse-glimmer-1.5-30b", "muse-glimmer-1.5-30b-bf16"]
        );
        for model in &CATALOGUE {
            assert_eq!(by_id(model.id), Some(model));
            // The id is a directory's name and the name the server answers to.
            assert!(id_shaped(model.id), "{}", model.id);
            assert!(file_name_ok(model.file) && model.file.ends_with(".gguf"), "{}", model.file);
            assert!(hex(model.sha256, 64), "{}: sha256", model.id);
            assert!(hex(model.revision, 40), "{}: a revision is a commit, never a branch", model.id);
            assert!(model.revision.bytes().any(|b| b != b'0'), "{}: the revision is the published one, never a stand-in", model.id);
            assert!(model.bytes > 1 << 30, "{}", model.id);
            assert_eq!(model.default_context, DEFAULT_CONTEXT);
            assert!(model.context_ok(model.default_context).is_ok());
            assert!(SMALLEST_CONTEXT < model.default_context && model.default_context <= model.largest_context);
            assert_eq!(
                model.url(),
                format!("https://huggingface.co/{}/resolve/{}/{}", model.repository, model.revision, model.file)
            );
            assert!(!model.label.is_empty() && !model.licence.is_empty() && !model.quantisation.is_empty());
            // Whose model it is, as the model is told: its family's maker,
            // but for Prism ML's ternary build of Qwen3.8 27B, which is on
            // Qwen3.8's family and is Prism ML's model.
            let maker = match model.family {
                _ if model.name.starts_with("Ternary Bonsai") => "Prism ML",
                Family::Qwen35 | Family::Qwen38 | Family::Qwen4 => "Alibaba's Qwen family",
                Family::Inkling2 => "Thinking Machines Lab",
                Family::Glimmer15 => "Meta Superintelligence Labs",
            };
            assert_eq!(model.maker, maker);
            // Our own conversion, in a repository of its own, and each file
            // named after the model and the format of its weights: no two
            // files of the catalogue have one name. An image file is F16,
            // which the pinned llama.cpp multiplies in vector code on Arm and
            // on x86 alike; a model kept at BF16 reads images through its
            // projector at BF16 as well, since where it runs at all (a GPU,
            // an x86 processor from AVX on) BF16 is multiplied in vector code.
            assert!(!model.name.is_empty() && model.label.starts_with(model.name), "{}", model.id);
            let (name, format) = (model.name.replace(' ', "-"), if model.quantisation == "BF16" { "BF16" } else { "F16" });
            assert_eq!(model.repository, format!("William-WSDS/{}-GGUF", model.label.replace(' ', "-")));
            if model.converted {
                assert_eq!(
                    (model.file, model.images.file),
                    (format!("{name}-{}.gguf", model.quantisation).as_str(), format!("mmproj-{name}-{format}.gguf").as_str())
                );
            } else {
                // The maker's own files, under the maker's names: each
                // carries the model's name, the model file begins with it
                // and says its format, and the image file says what it is
                // (Prism ML's `<name>-mmproj-Q8_0.gguf`, Meta's
                // `mmproj-<name>-INT4.gguf`).
                assert!(model.file.starts_with(&format!("{name}-")) && model.file.contains(&format!("-{}", model.quantisation)), "{}", model.id);
                assert!(model.images.file.contains(&name) && model.images.file.contains("mmproj"), "{}", model.id);
            }
            // Its image file: another file of the same revision, with a name
            // and a size of its own, so that a size alone says which of the
            // two an upload brings.
            let images = model.part(Part::Images);
            assert_eq!(images, model.images);
            assert_eq!(model.part(Part::Model), CatalogueFile { file: model.file, bytes: model.bytes, sha256: model.sha256 });
            assert!(file_name_ok(images.file) && images.file.ends_with(".gguf") && images.file != model.file, "{}", images.file);
            assert!(hex(images.sha256, 64) && images.sha256 != model.sha256, "{}: the image file's sha256", model.id);
            assert!(images.bytes > 100 << 20 && images.bytes < model.bytes, "{}", model.id);
            assert_eq!((model.part_of_size(model.bytes), model.part_of_size(images.bytes), model.part_of_size(1)), (Some(Part::Model), Some(Part::Images), None));
            assert_eq!(
                model.url_of(Part::Images),
                format!("https://huggingface.co/{}/resolve/{}/{}", model.repository, model.revision, images.file)
            );
            assert_eq!(model.image_tokens, IMAGE_TOKENS);
        }
        assert_eq!(
            CATALOGUE.map(|m| m.bytes),
            [17_005_351_136, 54_657_728_736, 17_478_094_272, 36_078_191_936, 7_912_178_944, 15_686_273_440, 55_725_521_152]
        );
        assert_eq!(
            CATALOGUE.map(|m| m.images.bytes),
            [927_607_008, 931_145_952, 639_348_512, 899_283_168, 629_246_976, 1_664_293_760, 3_852_786_816]
        );
        assert_eq!(
            CATALOGUE.map(|m| m.family),
            [Family::Qwen38, Family::Qwen38, Family::Inkling2, Family::Qwen4, Family::Qwen38, Family::Glimmer15, Family::Glimmer15]
        );
        // The window each was trained for, as its own configuration gives it.
        assert_eq!(CATALOGUE.map(|m| m.largest_context), [262_144, 262_144, 1_048_576, 1_048_576, 262_144, 1_048_576, 1_048_576]);
        // No two files of the catalogue have one size: an upload that names
        // no model is told apart by its size as well.
        let mut sizes: Vec<u64> = CATALOGUE.iter().flat_map(|m| Part::ALL.map(|part| m.part(part).bytes)).collect();
        sizes.sort_unstable();
        sizes.dedup();
        assert_eq!(sizes.len(), CATALOGUE.len() * 2);
        assert_eq!((Part::Model.words(), Part::Images.words()), ("model file", "image file"));
        assert_eq!(by_id("qwen3.8-9b"), None);
        // The two that were taken out are names this release does not know.
        for gone in ["qwen3.5-4b", "qwen3.5-9b"] {
            assert_eq!(by_id(gone), None, "{gone}");
        }
        assert_eq!(by_id(""), None);
        assert!(SETTINGS_PATH.starts_with(SETTINGS_DIR));
    }

    /// The server's socket stands beside its key, in the directory root
    /// alone enters. llama.cpp's server takes a host for a socket's path by
    /// its end and splits a list of hosts at its commas, and the kernel
    /// takes a path of 107 bytes at most.
    #[test]
    fn the_servers_socket_stands_beside_its_key() {
        let keys = Some(Path::new(KEYS_DIR));
        assert_eq!((Path::new(SOCKET_PATH).parent(), Path::new(KEY_PATH).parent()), (keys, keys));
        assert_ne!(SOCKET_PATH, KEY_PATH);
        assert!(SOCKET_PATH.ends_with(".sock") && !SOCKET_PATH.contains(',') && SOCKET_PATH.len() <= 107, "{SOCKET_PATH}");
    }

    #[test]
    fn a_models_paths_are_under_its_own_directory() {
        let model = &CATALOGUE[0];
        let models = Path::new("/embra/data/models");
        assert_eq!(model.dir(models), Path::new("/embra/data/models/qwen3.8-27b"));
        assert_eq!(model.file_path(models), Path::new("/embra/data/models/qwen3.8-27b/Qwen3.8-27B-Q4_K_M.gguf"));
        assert_eq!(model.partial_path(models), Path::new("/embra/data/models/qwen3.8-27b/Qwen3.8-27B-Q4_K_M.gguf.partial"));
        assert_eq!(model.verified_path(models), Path::new("/embra/data/models/qwen3.8-27b/verified"));
        // The image file stands beside it, with a download and a record of its own.
        assert_eq!(model.path_of(Part::Images, models), Path::new("/embra/data/models/qwen3.8-27b/mmproj-Qwen3.8-27B-F16.gguf"));
        assert_eq!(model.partial_of(Part::Images, models), Path::new("/embra/data/models/qwen3.8-27b/mmproj-Qwen3.8-27B-F16.gguf.partial"));
        assert_eq!(model.verified_of(Part::Images, models), Path::new("/embra/data/models/qwen3.8-27b/verified-images"));
        assert_eq!((model.path_of(Part::Model, models), model.verified_of(Part::Model, models)), (model.file_path(models), model.verified_path(models)));
    }

    #[test]
    fn a_window_is_between_the_smallest_and_the_models_largest() {
        let model = &CATALOGUE[0];
        assert_eq!(model.context_ok(SMALLEST_CONTEXT), Ok(SMALLEST_CONTEXT));
        assert_eq!(model.context_ok(262_144), Ok(262_144));
        for bad in [0, 1, SMALLEST_CONTEXT - 1, 262_145, u32::MAX] {
            let reason = model.context_ok(bad).unwrap_err();
            assert!(reason.contains("Qwen3.8 27B") && reason.contains("262144"), "{reason}");
        }
    }

    #[test]
    fn the_settings_read_back_and_no_model_is_a_record_too() {
        let wanted = Wanted { model: &CATALOGUE[1], context: 32_768 };
        assert_eq!(parse_settings(&settings_text(Some(&wanted))), Ok(Some(wanted)));
        assert_eq!(parse_settings(&settings_text(None)), Ok(None));
        assert_eq!(parse_settings(""), Ok(None));
        assert_eq!(parse_settings("\n# a note\n\n"), Ok(None));
        // Without a window the model gets its own.
        assert_eq!(parse_settings("model=qwen3.8-27b\n"), Ok(Some(Wanted::new(&CATALOGUE[0]))));
        assert_eq!(Wanted::new(&CATALOGUE[0]).context, 65_536);
        assert_eq!(parse_settings("  context = 4096 \n  model = qwen3.8-27b  \n"), Ok(Some(Wanted { model: &CATALOGUE[0], context: 4_096 })));
    }

    #[test]
    fn a_settings_record_with_a_line_that_is_not_accepted_is_refused_whole() {
        for (record, part) in [
            ("model=qwen3.8-27b\nthreads=8\n", "not a setting this release knows"),
            ("model=qwen9\n", "not a native model this release knows"),
            ("model=qwen3.8-27b\nmodel=qwen3.8-27b-bf16\n", "named twice"),
            ("model=qwen3.8-27b\ncontext=4096\ncontext=8192\n", "named twice"),
            ("context=4096\n", "a context window without a model"),
            ("model=qwen3.8-27b\ncontext=many\n", "not a number of tokens"),
            ("model=qwen3.8-27b\ncontext=-1\n", "not a number of tokens"),
            ("model=qwen3.8-27b\ncontext=0\n", "is not a context window"),
            ("model=qwen3.8-27b\ncontext=262145\n", "is not a context window"),
            ("model=qwen3.8-27b\nload it\n", "not a line of the record"),
            ("model=\n", "not a native model this release knows"),
            ("MODEL=qwen3.8-27b\n", "not a setting this release knows"),
        ] {
            let reason = parse_settings(record).expect_err(record);
            assert!(reason.contains(part), "{record:?}: {reason}");
        }
        // A refusal quotes the line, and no more than a line's worth of it.
        let long = format!("model={}\n", "x".repeat(4_000));
        assert!(parse_settings(&long).unwrap_err().len() < 200);
    }

    #[test]
    fn the_settings_are_written_whole_and_a_missing_file_wants_no_model() {
        let dir = crate::net::tests::scratch("native-settings");
        let path = dir.join("native-model").join("settings");
        assert_eq!(read_settings(&path), Ok(None));
        let wanted = Wanted::new(&CATALOGUE[0]);
        write_settings(&path, Some(&wanted)).unwrap();
        assert_eq!(read_settings(&path), Ok(Some(wanted)));
        assert!(!path.with_extension("tmp").exists(), "the temporary file is gone");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("# embraOS native model (experimental)"));
        write_settings(&path, None).unwrap();
        assert_eq!(read_settings(&path), Ok(None));
        // What is no text is no record, and says so.
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_settings(&path).unwrap_err().contains("could not be read"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_state_reads_back_by_its_name() {
        for state in ServiceState::ALL {
            assert_eq!(ServiceState::parse(state.as_str()), Some(state));
        }
        assert_eq!(ServiceState::parse("Ready"), None);
        assert_eq!(ServiceState::parse(""), None);
        let running: Vec<&str> = ServiceState::ALL.into_iter().filter(|s| s.runs()).map(ServiceState::as_str).collect();
        assert_eq!(running, ["loading", "ready"]);
    }

    /// The answers of a machine with a Radeon that shares its memory (an
    /// AMD processor's), of one with an NVIDIA card beside it, and of one
    /// with none; the log lines stand where the two streams put them.
    #[test]
    fn the_devices_are_read_from_the_list_and_a_card_of_its_own_comes_before_a_shared_gpu() {
        let strix = "0.00.010.112 D ggml_vulkan: Found 1 Vulkan devices:\n\
                     0.00.010.390 D ggml_vulkan: 0 = AMD Radeon 8060S Graphics (RADV GFX1151) (radv) | uma: 1 | rebar: 0 | fp16: 1 | bf16: 0 | fp4: 0 | warp size: 64 | shared memory: 65536 | int dot: 1 | matrix cores: KHR_coopmat\n\
                     Available devices:\n\
                     0.00.427.675 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-zen4.so\n\
                     \x20 Vulkan0: AMD Radeon 8060S Graphics (RADV GFX1151) (98304 MiB, 97012 MiB free)\n";
        let devices = devices_of_answer(strix);
        assert_eq!(
            devices,
            [Device { name: "Vulkan0".into(), description: "AMD Radeon 8060S Graphics (RADV GFX1151)".into(), total_mib: 98304, free_mib: 97012, unified: true }]
        );
        assert_eq!(chosen_device(&devices).map(|d| d.name.as_str()), Some("Vulkan0"), "a shared GPU before the processor");
        assert_eq!(backend_of_answer(strix), Some("zen4"), "the processor's backend is read from the same answer");

        // The answer of llama.cpp's build b13494 on an Intel processor's GPU, as the image's own program gave it:
        // the Vulkan backend's line for a device has a field more, and a line of its own says how its shaders
        // are made. CUDA's backend loads without a device and lists none.
        let intel = "0.00.281.591 E ggml_cuda_init: failed to initialize CUDA: no CUDA-capable device is detected\n\
                     0.00.281.599 I load_backend: loaded CUDA backend from /usr/lib/llama-cpp/libggml-cuda.so\n\
                     0.00.291.742 D ggml_vulkan: Found 1 Vulkan devices:\n\
                     0.00.291.847 D ggml_vulkan: 0 = Intel(R) Iris(R) Xe Graphics (RPL-P) (Intel open-source Mesa driver) | uma: 1 | rebar: 1 | fp16: 1 | bf16: 0 | fp8: 0 | fp4: 0 | warp size: 32 | shared memory: 49152 | int dot: 1 | matrix cores: none\n\
                     0.00.291.848 D ggml_vulkan: codegen: on (shaderc)\n\
                     0.00.291.849 I load_backend: loaded Vulkan backend from /usr/lib/llama-cpp/libggml-vulkan.so\n\
                     0.00.297.098 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-alderlake.so\n\
                     Available devices:\n\
                     \x20 Vulkan0: Intel(R) Iris(R) Xe Graphics (RPL-P) (70479 MiB, 63431 MiB free)\n";
        assert_eq!(
            devices_of_answer(intel),
            [Device { name: "Vulkan0".into(), description: "Intel(R) Iris(R) Xe Graphics (RPL-P)".into(), total_mib: 70479, free_mib: 63431, unified: true }]
        );
        assert_eq!(backend_of_answer(intel), Some("alderlake"), "the processor's backend, after the two GPU backends' lines");
        assert!(answer_has_the_list(intel));

        let both = "0.00.1 I ggml_cuda_init: found 1 CUDA devices:\n\
                    0.00.1 I   Device 0: NVIDIA GeForce RTX 3080 Ti, compute capability 8.6, VMM: yes\n\
                    0.00.2 D ggml_vulkan: 0 = AMD Radeon Graphics (RADV RAPHAEL_MENDOCINO) (radv) | uma: 1 | fp16: 1\n\
                    Available devices:\r\n\
                    \x20 CUDA0: NVIDIA GeForce RTX 3080 Ti (12288 MiB, 11850 MiB free)\r\n\
                    \x20 Vulkan0: AMD Radeon Graphics (RADV RAPHAEL_MENDOCINO) (32768 MiB, 30000 MiB free)\n";
        let devices = devices_of_answer(both);
        assert_eq!(devices.iter().map(|d| (d.name.as_str(), d.unified)).collect::<Vec<_>>(), [("CUDA0", false), ("Vulkan0", true)]);
        assert_eq!(chosen_device(&devices).map(|d| d.name.as_str()), Some("CUDA0"), "CUDA first");

        // Two Vulkan devices: the card of its own before the shared one,
        // whatever their order.
        let two = "ggml_vulkan: 0 = AMD Radeon Graphics (RADV) (radv) | uma: 1\nggml_vulkan: 1 = AMD Radeon RX 7900 XTX (RADV NAVI31) (radv) | uma: 0\n\
                   Available devices:\n  Vulkan0: AMD Radeon Graphics (RADV) (16384 MiB, 15000 MiB free)\n  Vulkan1: AMD Radeon RX 7900 XTX (RADV NAVI31) (24560 MiB, 24000 MiB free)\n";
        assert_eq!(chosen_device(&devices_of_answer(two)).map(|d| d.name.as_str()), Some("Vulkan1"));

        // A virtual machine's card that offers Vulkan: the host's GPU, by
        // the words Mesa's Venus driver names it with. It is taken when it
        // is the one device, after a card handed to the virtual machine
        // whole, and after CUDA's.
        let venus = "ggml_vulkan: 0 = Virtio-GPU Venus (NVIDIA GeForce RTX 3080 Ti) (venus) | uma: 0 | fp16: 1\n\
                     Available devices:\n  Vulkan0: Virtio-GPU Venus (NVIDIA GeForce RTX 3080 Ti) (12288 MiB, 12000 MiB free)\n";
        let devices = devices_of_answer(venus);
        assert_eq!(devices.iter().map(|d| (d.description.as_str(), d.through_the_hypervisor())).collect::<Vec<_>>(), [("Virtio-GPU Venus (NVIDIA GeForce RTX 3080 Ti)", true)]);
        assert_eq!(chosen_device(&devices).map(|d| d.name.as_str()), Some("Vulkan0"), "the one device there is");
        let beside_a_card = "ggml_vulkan: 0 = Virtio-GPU Venus (AMD Radeon RX 7900 XTX (RADV NAVI31)) (venus) | uma: 0\nggml_vulkan: 1 = AMD Radeon Graphics (RADV) (radv) | uma: 1\n\
                             Available devices:\n  Vulkan0: Virtio-GPU Venus (AMD Radeon RX 7900 XTX (RADV NAVI31)) (24560 MiB, 24000 MiB free)\n  Vulkan1: AMD Radeon Graphics (RADV) (16384 MiB, 15000 MiB free)\n";
        let devices = devices_of_answer(beside_a_card);
        assert_eq!(devices.iter().map(|d| d.through_the_hypervisor()).collect::<Vec<_>>(), [true, false]);
        assert_eq!(chosen_device(&devices).map(|d| d.name.as_str()), Some("Vulkan1"), "a card of the machine, even one that shares its memory, before the hypervisor's");
        let two_shared = "ggml_vulkan: 0 = Virtio-GPU Venus (Intel(R) Graphics (ADL GT2)) (venus) | uma: 1\nggml_vulkan: 1 = Virtio-GPU Venus (AMD Radeon RX 7900 XTX (RADV NAVI31)) (venus) | uma: 0\n\
                          Available devices:\n  Vulkan0: Virtio-GPU Venus (Intel(R) Graphics (ADL GT2)) (16384 MiB, 15000 MiB free)\n  Vulkan1: Virtio-GPU Venus (AMD Radeon RX 7900 XTX (RADV NAVI31)) (24560 MiB, 24000 MiB free)\n";
        assert_eq!(chosen_device(&devices_of_answer(two_shared)).map(|d| d.name.as_str()), Some("Vulkan1"), "of two of the hypervisor's, the card of its own");
        let with_cuda = format!("{venus}  CUDA0: NVIDIA GeForce RTX 3080 Ti (12288 MiB, 11850 MiB free)\n");
        assert_eq!(chosen_device(&devices_of_answer(&with_cuda)).map(|d| d.name.as_str()), Some("CUDA0"));
        // The words are the driver's alone: a card whose own name has them elsewhere, and CUDA's, are no such device.
        let named = |name: &str, description: &str| Device { name: name.into(), description: description.into(), total_mib: 1, free_mib: 1, unified: false };
        assert!(!named("Vulkan0", "AMD Radeon (Virtio-GPU Venus (x))").through_the_hypervisor());
        assert!(!named("CUDA0", "Virtio-GPU Venus (x)").through_the_hypervisor());
        assert_eq!(VENUS_DEVICE_PREFIX, "Virtio-GPU Venus (");

        // None: the processor.
        for none in ["Available devices:\n  (none)\n", "", "  Vulkan0: not after the block's head (1 MiB, 1 MiB free)\n"] {
            assert!(devices_of_answer(none).is_empty(), "{none:?}");
            assert_eq!(chosen_device(&devices_of_answer(none)), None);
        }
    }

    /// A list with none on it and no list at all are two answers: the first
    /// is the program's word on its GPUs, the second is not.
    #[test]
    fn an_answer_says_whether_its_list_came() {
        let none = "0.01.3 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-haswell.so\nAvailable devices:\r\n  (none)\n";
        assert!(answer_has_the_list(none) && devices_of_answer(none).is_empty());
        // A program that was ended before its list: the loader's lines and
        // no head.
        let no_list = "0.00.9 I load_backend: loaded CUDA backend from /usr/lib/llama-cpp/libggml-cuda.so\n";
        assert!(!answer_has_the_list(no_list) && !answer_has_the_list("") && !answer_has_the_list("  Available devices: none\n"));
    }

    /// The program's answer as the image's own build gives it, on three
    /// processors: the loader's line among the two lines of the list.
    #[test]
    fn the_backend_is_read_from_the_loaders_line_of_the_answer() {
        let answer = |file: &str| format!("Available devices:\n0.00.427.675 I load_backend: loaded CPU backend from {file}\n  (none)\n");
        assert_eq!(backend_of_answer(&answer("/usr/lib/llama-cpp/libggml-cpu-haswell.so")), Some("haswell"));
        assert_eq!(backend_of_answer(&answer("/usr/lib/llama-cpp/libggml-cpu-sse42.so")), Some("sse42"));
        assert_eq!(backend_of_answer(&answer("/usr/lib/llama-cpp/libggml-cpu-x64.so")), Some("x64"));
        assert_eq!(backend_of_answer(&answer("/usr/lib/llama-cpp/libggml-cpu-armv8.2_2.so")), Some("armv8.2_2"));
        assert_eq!(backend_of_answer(&answer("/usr/lib/llama-cpp/libggml-cpu-android_armv8.0_1.so")), Some("android_armv8.0_1"));
        // The line stands wherever the program's two streams put it, with
        // a carriage return or without.
        assert_eq!(backend_of_answer("load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-x64.so\r\nAvailable devices:\n"), Some("x64"));
        // No line of the loader's, a backend of another kind, a file that is
        // no backend of the directory: no name.
        for none in [
            "",
            "Available devices:\n  (none)\n",
            "0.00.1 I load_backend: loaded Vulkan backend from /usr/lib/llama-cpp/libggml-vulkan.so\n",
            "0.00.1 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-base.so\n",
            "0.00.1 I load_backend: loaded CPU backend from /tmp/libggml-cpu-haswell.so\n",
            "0.00.1 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/sub/libggml-cpu-haswell.so\n",
            "0.00.1 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-.so\n",
            "0.00.1 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-has well.so\n",
            "0.00.1 I load_backend: loaded CPU backend from \n",
        ] {
            assert_eq!(backend_of_answer(none), None, "{none:?}");
        }
        // The first line that names one is the answer.
        assert_eq!(
            backend_of_answer("x loaded CPU backend from /nowhere/libggml-cpu-a.so\ny loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-b.so\n"),
            Some("b")
        );
        assert_eq!(backend_of_file("/usr/lib/llama-cpp/libggml-cpu-haswell.so"), Some("haswell"));
        assert_eq!(backend_of_file("libggml-cpu-haswell.so"), None);
        assert!(backend_name_ok("armv9.2_2") && backend_name_ok("x64") && !backend_name_ok("") && !backend_name_ok("a b") && !backend_name_ok("a/b"));
        // The question loads no model and names no file: the list of
        // devices, at the verbosity of the library's debug lines (5), the
        // one that shows the Vulkan backend's line for each device; the
        // server runs at 3.
        assert_eq!(BACKEND_QUESTION, ["-lv", "5", "--list-devices"]);
        assert!(BACKEND_QUESTION.iter().all(|word| !word.contains('/') && *word != "-m" && *word != "--mmproj"));
    }

    #[test]
    fn the_status_reads_back_with_its_reason_on_one_line() {
        let ready = Status {
            state: ServiceState::Ready,
            model: Some(&CATALOGUE[0]),
            context: Some(65_536),
            pid: Some(412),
            since: 96,
            exits: 0,
            images: false,
            backend: None,
            device: None,
            reason: String::new(),
        };
        assert_eq!(ready.to_text(), "state=ready\nmodel=qwen3.8-27b\ncontext=65536\npid=412\nsince=96\nexits=0\n");
        assert_eq!(parse_status(&ready.to_text()), Ok(ready.clone()));

        // A server that was started with the model's image file says so, in
        // one more line; a record without the line is a server without it.
        let seeing = Status { images: true, ..ready };
        assert_eq!(seeing.to_text(), "state=ready\nmodel=qwen3.8-27b\ncontext=65536\npid=412\nsince=96\nexits=0\nimages=yes\n");
        assert_eq!(parse_status(&seeing.to_text()), Ok(seeing.clone()));

        // The backend the loader takes, once embrad has asked: one more
        // line, and a record without it is a backend nobody has named yet.
        let named = Status { backend: Some("armv8.2_2".to_string()), ..seeing };
        assert_eq!(named.to_text(), "state=ready\nmodel=qwen3.8-27b\ncontext=65536\npid=412\nsince=96\nexits=0\nimages=yes\nbackend=armv8.2_2\n");
        assert_eq!(parse_status(&named.to_text()), Ok(named.clone()));
        // The GPU it runs on: four more lines, read back whole; a status
        // without them is a server on the processor.
        let on_gpu = Status {
            device: Some(Device { name: "Vulkan0".into(), description: "AMD Radeon 8060S Graphics (RADV GFX1151)".into(), total_mib: 98304, free_mib: 0, unified: true }),
            ..named.clone()
        };
        assert!(on_gpu.to_text().ends_with("backend=armv8.2_2\ndevice=Vulkan0\ndevice_name=AMD Radeon 8060S Graphics (RADV GFX1151)\ndevice_mib=98304\ndevice_shared=yes\n"), "{}", on_gpu.to_text());
        assert_eq!(parse_status(&on_gpu.to_text()), Ok(on_gpu.clone()));
        assert_eq!(parse_status("state=off\ndevice=CUDA 0\n"), Err("device=CUDA 0: not a device's name".to_string()));
        assert_eq!(parse_status("state=off\ndevice=CUDA0\ndevice_shared=maybe\n"), Err("device_shared=maybe: yes or no".to_string()));
        assert_eq!(parse_status("state=off\nbackend=haswell\n").map(|s| s.backend), Ok(Some("haswell".to_string())));
        for bad in ["", "has well", "../x64", "a/b", &"x".repeat(41)] {
            assert_eq!(parse_status(&format!("state=off\nbackend={bad}\n")), Err(format!("backend={bad}: not a backend's name")), "{bad:?}");
        }
        assert_eq!(parse_status("state=off\nbackend=x64\nbackend=x64\n"), Err("backend=x64: named twice".to_string()));
        // A name the grammar refuses is never written: the record stays one a reader takes.
        let odd = Status { backend: Some("two words".to_string()), ..named };
        assert!(!odd.to_text().contains("backend="), "{}", odd.to_text());
        assert_eq!(parse_status("state=off\nimages=no\n").map(|s| s.images), Ok(false));
        assert_eq!(parse_status("state=off\nimages=maybe\n"), Err("images=maybe: yes or no".to_string()));
        assert_eq!(parse_status("state=off\nimages=yes\nimages=yes\n"), Err("images=yes: named twice".to_string()));

        let off = Status::of(ServiceState::Off, 7);
        assert_eq!(off.to_text(), "state=off\nsince=7\nexits=0\n");
        assert_eq!(parse_status(&off.to_text()), Ok(off));

        let mut halted = Status::of(ServiceState::Halted, 300);
        halted.model = Some(&CATALOGUE[1]);
        halted.context = Some(65_536);
        halted.exits = 3;
        halted.reason = "ended with signal 9\nafter 4 s  = out of memory?".to_string();
        let text = halted.to_text();
        assert_eq!(text.lines().count(), 6, "{text}");
        let back = parse_status(&text).unwrap();
        assert_eq!(back.reason, "ended with signal 9 after 4 s = out of memory?");
        assert_eq!((back.state, back.model, back.exits), (ServiceState::Halted, Some(&CATALOGUE[1]), 3));
        // A reason is cut, never a record made longer than a reader takes.
        assert_eq!(one_line(&"é".repeat(1_000)).chars().count(), 300);
    }

    #[test]
    fn a_status_that_is_not_whole_is_refused() {
        for (record, part) in [
            ("", "names no state"),
            ("model=qwen3.8-27b\n", "names no state"),
            ("state=sleeping\n", "not a state"),
            ("state=ready\n", "without a model, a window and a process"),
            ("state=loading\nmodel=qwen3.8-27b\ncontext=65536\n", "without a model, a window and a process"),
            ("state=ready\nmodel=qwen3.8-27b\ncontext=65536\npid=0\n", "not a process"),
            ("state=off\nstate=ready\n", "named twice"),
            ("state=off\nmodel=llama\n", "not a native model this release knows"),
            ("state=off\nsince=soon\n", "not a number of seconds"),
            ("state=off\nexits=-2\n", "not a count"),
            ("state=off\nrss=1\n", "not a field this release knows"),
            ("state=off\nnonsense\n", "not a line of the record"),
        ] {
            let reason = parse_status(record).expect_err(record);
            assert!(reason.contains(part), "{record:?}: {reason}");
        }
    }

    #[test]
    fn the_status_is_written_whole_and_a_missing_one_is_none() {
        let dir = crate::net::tests::scratch("native-status");
        let path = dir.join("embra").join("native-model-status");
        assert_eq!(read_status(&path), Ok(None));
        let mut status = Status::of(ServiceState::Unavailable, 12);
        status.model = Some(&CATALOGUE[0]);
        status.reason = "the file was never checked".to_string();
        write_status(&path, &status).unwrap();
        assert_eq!(read_status(&path), Ok(Some(status)));
        assert!(!path.with_extension("tmp").exists(), "the temporary file is gone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_verification_record_reads_back() {
        let record = Verified {
            file: "Qwen3.8-27B-Q4_K_M.gguf".to_string(),
            bytes: 17_005_351_136,
            sha256: CATALOGUE[0].sha256.to_string(),
            mtime: (1_763_829_000, 5),
        };
        let text = record.to_text();
        assert!(text.ends_with("mtime=1763829000.000000005\n"), "{text}");
        assert_eq!(parse_verified(&text), Ok(record.clone()));
        assert!(record.names(&CATALOGUE[0].part(Part::Model)) && !record.names(&CATALOGUE[1].part(Part::Model)));
        assert!(!record.names(&CATALOGUE[0].part(Part::Images)), "a record of the model file says nothing for the image file");
        // A time before the epoch is a time.
        let old = Verified { mtime: (-3, 999_999_999), ..record };
        assert_eq!(parse_verified(&old.to_text()), Ok(old));
    }

    #[test]
    fn a_verification_record_that_is_not_whole_is_refused() {
        let sha = CATALOGUE[0].sha256;
        let whole = format!("file=m.gguf\nbytes=10\nsha256={sha}\nmtime=5.000000000\n");
        assert!(parse_verified(&whole).is_ok());
        for (record, part) in [
            (String::new(), "lacks one of"),
            (format!("file=m.gguf\nbytes=10\nsha256={sha}\n"), "lacks one of"),
            (whole.replace("file=m.gguf", "file=../m.gguf"), "not a file's name"),
            (whole.replace("file=m.gguf", "file="), "not a file's name"),
            (whole.replace("file=m.gguf", "file=.."), "not a file's name"),
            (whole.replace("bytes=10", "bytes=ten"), "not a size"),
            (whole.replace(sha, &sha.to_uppercase()), "not a sha256"),
            (whole.replace(sha, &sha[..63]), "not a sha256"),
            (whole.replace("mtime=5.000000000", "mtime=5"), "not a time"),
            (whole.replace("mtime=5.000000000", "mtime=5.5"), "not a time"),
            (whole.replace("mtime=5.000000000", "mtime=5.-00000001"), "not a time"),
            (whole.replace("mtime=5.000000000", "mtime=now.000000000"), "not a time"),
            (format!("{whole}bytes=11\n"), "named twice"),
            (format!("{whole}checked=yes\n"), "not a field this release knows"),
            (format!("{whole}checked\n"), "not a line of the record"),
        ] {
            let reason = parse_verified(&record).expect_err(&record);
            assert!(reason.contains(part), "{record:?}: {reason}");
        }
    }

    /// A stand-in catalogue entry whose files a test can afford to write.
    fn small() -> NativeModel {
        NativeModel {
            id: "small",
            file: "small.gguf",
            bytes: 5,
            images: CatalogueFile { file: "small-images.gguf", bytes: 3, sha256: CATALOGUE[0].images.sha256 },
            ..CATALOGUE[0]
        }
    }

    /// Each of a model's two files stands by itself: the image file can be
    /// there or not, checked or not, whatever the model file is.
    #[test]
    fn the_image_file_is_installed_by_a_record_of_its_own() {
        let models = crate::net::tests::scratch("native-installed-images");
        let model = small();
        std::fs::create_dir_all(model.dir(&models)).unwrap();
        std::fs::write(model.file_path(&models), b"gguf!").unwrap();
        write_verified(&model.verified_path(&models), &Verified::of(&model, &std::fs::metadata(model.file_path(&models)).unwrap())).unwrap();
        assert_eq!((installed(&model, &models), installed_part(&model, Part::Images, &models)), (Installed::Verified, Installed::No));

        std::fs::write(model.partial_of(Part::Images, &models), b"mm").unwrap();
        assert_eq!(installed_part(&model, Part::Images, &models), Installed::Partial(2));
        std::fs::rename(model.partial_of(Part::Images, &models), model.path_of(Part::Images, &models)).unwrap();
        std::fs::write(model.path_of(Part::Images, &models), b"mmp").unwrap();
        assert_eq!(installed_part(&model, Part::Images, &models), Installed::Unverified("the file was never checked".to_string()));

        // The model file's record says nothing for the image file.
        let wrong = Verified::of(&model, &std::fs::metadata(model.path_of(Part::Images, &models)).unwrap());
        write_verified(&model.verified_of(Part::Images, &models), &wrong).unwrap();
        assert_eq!(installed_part(&model, Part::Images, &models), Installed::Unverified("the file was checked as another release's file".to_string()));

        let record = Verified::of_part(&model, Part::Images, &std::fs::metadata(model.path_of(Part::Images, &models)).unwrap());
        assert_eq!((record.file.as_str(), record.bytes, record.sha256.as_str()), ("small-images.gguf", 3, model.images.sha256));
        write_verified(&model.verified_of(Part::Images, &models), &record).unwrap();
        assert_eq!((installed(&model, &models), installed_part(&model, Part::Images, &models)), (Installed::Verified, Installed::Verified));

        // And the other way round: the model file gone, the image file as it was.
        std::fs::remove_file(model.file_path(&models)).unwrap();
        assert_eq!((installed(&model, &models), installed_part(&model, Part::Images, &models)), (Installed::No, Installed::Verified));
        std::fs::remove_dir_all(&models).unwrap();
    }

    #[test]
    fn a_file_is_installed_when_its_record_still_describes_it() {
        let models = crate::net::tests::scratch("native-installed");
        let model = small();
        assert_eq!(installed(&model, &models), Installed::No);

        std::fs::create_dir_all(model.dir(&models)).unwrap();
        std::fs::write(model.partial_path(&models), b"gg").unwrap();
        assert_eq!(installed(&model, &models), Installed::Partial(2));

        // The file without a record: nobody checked it.
        std::fs::rename(model.partial_path(&models), model.file_path(&models)).unwrap();
        std::fs::write(model.file_path(&models), b"gguf!").unwrap();
        assert_eq!(installed(&model, &models), Installed::Unverified("the file was never checked".to_string()));

        // The record of the file as it is.
        let meta = std::fs::metadata(model.file_path(&models)).unwrap();
        let record = Verified::of(&model, &meta);
        assert_eq!((record.file.as_str(), record.bytes, record.sha256.as_str()), ("small.gguf", 5, model.sha256));
        write_verified(&model.verified_path(&models), &record).unwrap();
        assert_eq!(installed(&model, &models), Installed::Verified);

        // The same bytes written at another time: changed, as far as a start can tell.
        let moved = Verified { mtime: (record.mtime.0 - 60, record.mtime.1), ..record.clone() };
        write_verified(&model.verified_path(&models), &moved).unwrap();
        assert_eq!(installed(&model, &models), Installed::Unverified("the file changed since it was checked".to_string()));

        // Another size on disk than the record's.
        write_verified(&model.verified_path(&models), &record).unwrap();
        std::fs::write(model.file_path(&models), b"gguf!!").unwrap();
        assert_eq!(installed(&model, &models), Installed::Unverified("the file changed since it was checked".to_string()));

        // A record of another file: a release whose catalogue pinned other bytes.
        let other = Verified { sha256: CATALOGUE[1].sha256.to_string(), ..record.clone() };
        write_verified(&model.verified_path(&models), &other).unwrap();
        assert_eq!(installed(&model, &models), Installed::Unverified("the file was checked as another release's file".to_string()));

        // A record that is no record.
        std::fs::write(model.verified_path(&models), "checked=yes\n").unwrap();
        match installed(&model, &models) {
            Installed::Unverified(reason) => assert!(reason.starts_with("the verification record is not valid ("), "{reason}"),
            other => panic!("{other:?}"),
        }

        // A directory in the file's place.
        std::fs::remove_file(model.file_path(&models)).unwrap();
        std::fs::create_dir(model.file_path(&models)).unwrap();
        assert_eq!(installed(&model, &models), Installed::Unverified("what stands in the file's place is not a file".to_string()));
        std::fs::remove_dir_all(&models).unwrap();
    }

    /// The three parsers take whatever stands in a file: none panics, and
    /// none accepts what it did not write.
    #[test]
    fn hostile_bytes_never_panic_a_parser() {
        let mut samples: Vec<String> = [
            "=", "==", "=\n=\n", "\0", "state=\0", "model=\u{202e}qwen3.8-27b", "context=99999999999999999999",
            "since=-1", "pid=4294967296", "mtime=.", "mtime=9223372036854775808.000000000", "mtime=1.0000000000",
            "bytes=18446744073709551616", "file=a/b", "reason==\n", "\r\n\r\n", "#", "state", "state=ready\r\nmodel=qwen3.8-27b\r\ncontext=65536\r\npid=1\r\n",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        samples.push("x".repeat(1 << 16));
        samples.push("model=".to_string() + &"é".repeat(5_000));
        samples.push("a=b\n".repeat(10_000));
        // A fixed stream of bytes, read as text the way a file is.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for round in 0..2_000 {
            let mut bytes = Vec::with_capacity(96);
            for _ in 0..(8 + round % 89) {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                // Mostly the bytes a record is made of, so lines and keys do form.
                let pick = (seed >> 33) as usize;
                let alphabet = b"=\n\n #.-0123456789abcdefstmoelnxzivrpyhqgwu";
                bytes.push(if pick.is_multiple_of(11) { (seed >> 40) as u8 } else { alphabet[pick % alphabet.len()] });
            }
            samples.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        let mut accepted = 0;
        for sample in &samples {
            accepted += usize::from(matches!(parse_settings(sample), Ok(Some(_))));
            accepted += usize::from(parse_status(sample).is_ok());
            accepted += usize::from(parse_verified(sample).is_ok());
            accepted += usize::from(parse_accepted(sample).is_ok());
        }
        // One sample is a whole status with CRLF line ends; nothing else forms a record.
        assert_eq!(accepted, 1, "of {} samples", samples.len());
    }

    /// A model that comes with a policy on its use is open on a machine
    /// until the operator's acceptance is recorded there, of the policy at
    /// the date the catalogue read it. A model with its licence alone has
    /// nothing to accept, and nothing is written for it.
    #[test]
    fn a_models_terms_are_settled_by_a_record_of_the_policy_as_the_catalogue_read_it() {
        let state = crate::net::tests::scratch("native-terms");
        let settings = state.join("native-model").join("settings");
        let terms = terms_dir(&settings);
        assert_eq!(terms, state.join("native-model").join("terms"));
        assert_eq!(terms_dir(Path::new(SETTINGS_PATH)), Path::new(TERMS_DIR), "beside the settings, in the OS too");
        let (plain, inkling) = (by_id("qwen3.8-27b").unwrap(), by_id("inkling-2-mini").unwrap());
        assert_eq!(terms_path(&terms, inkling), terms.join("inkling-2-mini"));

        // The licence alone: settled, and an acceptance writes nothing.
        assert_eq!(terms_of(plain, &terms), Terms::None);
        assert!(terms_settled(plain, &terms) && terms_open_words(plain).is_none());
        assert_eq!(accept_terms(plain, &terms, 1, "console").unwrap(), None);
        assert!(!terms.exists(), "nothing was written for a model without a policy");

        // A policy: open until it is accepted here.
        assert_eq!(terms_of(inkling, &terms), Terms::Open("no acceptance is recorded".to_string()));
        assert!(!terms_settled(inkling, &terms));
        assert_eq!(
            terms_open_words(inkling).as_deref(),
            Some("inkling-2-mini comes with its maker's Model Acceptable Use Policy, which is not accepted on this machine: /native terms inkling-2-mini shows it, and /native accept inkling-2-mini accepts it")
        );
        let accepted = accept_terms(inkling, &terms, 1_764_183_000, "wizard").unwrap().unwrap();
        assert_eq!(
            accepted,
            Accepted { policy: "Model Acceptable Use Policy".into(), reviewed: "July 15, 2026".into(), at: 1_764_183_000, by: "wizard".into() }
        );
        assert_eq!(
            std::fs::read_to_string(terms_path(&terms, inkling)).unwrap(),
            "policy=Model Acceptable Use Policy\nreviewed=July 15, 2026\nat=1764183000\nby=wizard\n"
        );
        assert_eq!(parse_accepted(&accepted.to_text()), Ok(accepted.clone()));
        assert_eq!(terms_of(inkling, &terms), Terms::Accepted(accepted));
        assert!(terms_settled(inkling, &terms));
        // A model's name may carry a dot: its record is written under its
        // whole name, and nothing is left beside it.
        let dotted = NativeModel { id: "tiny3.5-1b", use_policy: inkling.use_policy, ..CATALOGUE[0] };
        assert!(!terms_settled(&dotted, &terms));
        accept_terms(&dotted, &terms, 3, "command").unwrap().unwrap();
        assert!(terms_settled(&dotted, &terms));
        let mut names: Vec<String> = std::fs::read_dir(&terms).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["inkling-2-mini", "tiny3.5-1b"], "one record a model, and no temporary file");
        // A word that would not stand in the record's line is not written.
        assert_eq!(accept_terms(inkling, &terms, 2, "a\nb").unwrap().unwrap().by, "unnamed");

        // An acceptance of the policy at another date is not one of this release's reading.
        std::fs::write(terms_path(&terms, inkling), "policy=Model Acceptable Use Policy\nreviewed=March 1, 2026\nat=5\nby=console\n").unwrap();
        assert_eq!(
            terms_of(inkling, &terms),
            Terms::Open("the acceptance recorded is of the Model Acceptable Use Policy of March 1, 2026, and this release read the Model Acceptable Use Policy of July 15, 2026".to_string())
        );
        // A record that is not whole, or carries a line it does not know, settles nothing.
        for (record, part) in [
            ("policy=Model Acceptable Use Policy\nreviewed=July 15, 2026\nat=5\n", "lacks one of policy, reviewed, at and by"),
            ("policy=Model Acceptable Use Policy\nreviewed=July 15, 2026\nat=soon\nby=console\n", "not a time"),
            ("policy=Model Acceptable Use Policy\nreviewed=July 15, 2026\nat=5\nby=console\nby=wizard\n", "named twice"),
            ("policy=Model Acceptable Use Policy\nreviewed=July 15, 2026\nat=5\nby=console\nsigned=yes\n", "not a field this release knows"),
            ("policy=\nreviewed=July 15, 2026\nat=5\nby=console\n", "not a value of the record"),
            ("accepted\n", "not a line of the record"),
            ("", "lacks one of policy, reviewed, at and by"),
        ] {
            std::fs::write(terms_path(&terms, inkling), record).unwrap();
            let Terms::Open(why) = terms_of(inkling, &terms) else { panic!("{record:?} settled the terms") };
            assert!(why.starts_with("the acceptance's record is not valid (") && why.contains(part), "{record:?}: {why}");
            assert!(!terms_settled(inkling, &terms));
        }
        std::fs::remove_dir_all(&state).unwrap();
    }

    /// What a model's terms are, in the catalogue: the Qwen models come with
    /// their licence alone, Inkling 2 Mini and Muse Glimmer 1.5 30B each with
    /// its maker's policy. The
    /// notice is what a console shows: plain text of the installer's width,
    /// naming the policy's address, the maker and where the licence passes
    /// the terms on. Meta's policy is a file of the model's repository whose
    /// address is longer than that width: its notice names the repository
    /// and the file.
    #[test]
    fn a_policy_on_a_models_use_is_named_with_its_licence_and_its_notice_fits_a_console() {
        let fits = |policy: &UsePolicy, must: &[&str]| {
            assert!(terms_value_ok(policy.name) && terms_value_ok(policy.reviewed), "both go into a record's line");
            let notice = policy.notice;
            assert!(notice.is_ascii() && notice.lines().all(|line| line.len() <= 74 && line.trim_end() == line), "{notice}");
            assert!(!notice.starts_with('\n') && !notice.ends_with('\n'));
            for must in must.iter().chain(&["Apache License 2.0", "LICENSE, Section 5 and", "Schedule A", "Known limitations"]) {
                assert!(notice.contains(must), "{must}: {notice}");
            }
            let said = notice.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(said.ends_with(" While a native model leads, it is itself the judge of the replicant check."), "{notice}");
        };
        for model in &CATALOGUE {
            match (model.family, model.use_policy) {
                (Family::Qwen35 | Family::Qwen38 | Family::Qwen4, None) => assert_eq!(model.licence_words(), "Apache-2.0"),
                (Family::Inkling2, Some(policy)) => {
                    assert_eq!(model.licence_words(), "Apache-2.0, with its maker's Model Acceptable Use Policy");
                    assert_eq!((policy.name, policy.reviewed), ("Model Acceptable Use Policy", "July 15, 2026"));
                    assert_eq!(policy.url, "https://thinkingmachines.ai/model-acceptable-use-policy/");
                    fits(&policy, &[policy.url, model.label, "Thinking Machines Lab, Inc."]);
                }
                (Family::Glimmer15, Some(policy)) => {
                    assert_eq!(model.licence_words(), "Apache-2.0, with its maker's Muse Glimmer Usage Policy");
                    assert_eq!((policy.name, policy.reviewed), ("Muse Glimmer Usage Policy", "December 18, 2026"));
                    assert_eq!(policy.url, "https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B/blob/main/USAGE_POLICY.md");
                    assert!(policy.url.len() > 74, "longer than a line of the notice");
                    let (repository, file) = policy.url.split_once("/blob/main/").unwrap();
                    // The notice is one for the model's two files: it names
                    // the model, which both labels begin with.
                    fits(&policy, &[repository, file, model.name, "Meta Platforms, Inc.", "under 18"]);
                    assert!(model.label.starts_with(model.name));
                }
                (family, policy) => panic!("{}: {family:?} with {policy:?}", model.id),
            }
        }
        // One policy, and one notice, for the two files of one model.
        assert_eq!(by_id("muse-glimmer-1.5-30b").unwrap().use_policy, by_id("muse-glimmer-1.5-30b-bf16").unwrap().use_policy);
    }

    /// Two files of one model are two entries, and an acceptance is an
    /// entry's: the record is named after the entry, so the operator who
    /// accepted Meta's policy for one file of Muse Glimmer 1.5 30B is asked
    /// again before the other is first installed.
    #[test]
    fn an_acceptance_is_of_one_entry_and_two_files_of_one_model_are_asked_for_each() {
        let state = crate::net::tests::scratch("native-terms-two-files");
        let terms = terms_dir(&state.join("native-model").join("settings"));
        let (glimmer, bf16) = (by_id("muse-glimmer-1.5-30b").unwrap(), by_id("muse-glimmer-1.5-30b-bf16").unwrap());
        assert_eq!(
            terms_open_words(bf16).as_deref(),
            Some("muse-glimmer-1.5-30b-bf16 comes with its maker's Muse Glimmer Usage Policy, which is not accepted on this machine: /native terms muse-glimmer-1.5-30b-bf16 shows it, and /native accept muse-glimmer-1.5-30b-bf16 accepts it")
        );
        let accepted = accept_terms(glimmer, &terms, 1_766_400_000, "command").unwrap().unwrap();
        assert_eq!(accepted.to_text(), "policy=Muse Glimmer Usage Policy\nreviewed=December 18, 2026\nat=1766400000\nby=command\n");
        assert!(terms_settled(glimmer, &terms) && !terms_settled(bf16, &terms));
        assert_eq!(terms_of(bf16, &terms), Terms::Open(NO_ACCEPTANCE.to_string()));
        accept_terms(bf16, &terms, 1_766_400_060, "question").unwrap().unwrap();
        assert!(terms_settled(glimmer, &terms) && terms_settled(bf16, &terms));
        std::fs::remove_dir_all(&state).unwrap();
    }

    /// Which files carry a block for drafting, as each file's own metadata
    /// says (`nextn_predict_layers` 1 in the five Qwen files and in Ternary
    /// Bonsai 2.5 27B's, the key absent from Inkling 2 Mini's and from Muse
    /// Glimmer 1.5 30B's two; read with llama.cpp's gguf-py). The
    /// model server is given the draft's argument for these and for no
    /// other: it ends at its start when asked to draft with a file that
    /// has no such block.
    #[test]
    fn the_models_that_draft_are_the_ones_whose_files_carry_the_block() {
        let drafting: Vec<&str> = CATALOGUE.iter().filter(|model| model.drafts).map(|model| model.id).collect();
        assert_eq!(drafting, ["qwen3.8-27b", "qwen3.8-27b-bf16", "qwen4-35b-a3b", "bonsai-2.5-27b"]);
        assert!(!by_id("inkling-2-mini").unwrap().drafts);
        assert!(!by_id("muse-glimmer-1.5-30b").unwrap().drafts && !by_id("muse-glimmer-1.5-30b-bf16").unwrap().drafts);
    }

    /// LICENSE, Schedule A, lists the native models a release may offer, and
    /// by its Section 16 "changes as models are added to or removed from
    /// the Software's catalogue": every model of the catalogue is named
    /// there as the operator reads it, with the repository of its maker
    /// that it was made from. The text is the operator's; a model that
    /// joins waits here for his line.
    #[test]
    fn the_licences_schedule_names_every_model_of_the_catalogue() {
        let text = include_str!("../../../LICENSE");
        let (_, schedule) = text.split_once("SCHEDULE A: THIRD-PARTY MODEL TERMS FOR NATIVE MODELS").expect("Schedule A");
        // Who judges while a native model leads, in Section A.1 and in each
        // section a model has of its own, as its notice says it.
        let said = schedule.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(said.contains(" While a Native Model leads an Intelligence, it is itself the judge of the Guardian's replicant check. "));
        assert_eq!(said.matches(", and this model is itself the judge of the replicant check. ").count(), 2);
        assert_eq!(said.matches("replicant check").count(), 3);
        let schedule = schedule.split_whitespace().collect::<Vec<_>>().join(" ");
        // By the model's own name: two files of one model are one model of
        // the schedule (William, 2026-12-12: "The existing license line is
        // enough" for Qwen3.8 27B at BF16).
        for model in &CATALOGUE {
            assert!(schedule.contains(model.name), "LICENSE, Schedule A, does not name {}", model.name);
            let source = format!("/{}", model.name.replace(' ', "-"));
            assert!(schedule.contains(&source), "LICENSE, Schedule A, does not name the repository {} was made from (…{source})", model.name);
        }
    }

    #[test]
    fn the_job_lock_is_held_by_one_and_seen_by_all_without_being_taken() {
        let models = crate::net::tests::scratch("native-lock").join("models");
        assert!(!job_running(&models), "no directory, no job");
        let held = job_lock(&models).unwrap().expect("the first job takes the lock");
        assert!(job_running(&models));
        assert!(job_lock(&models).unwrap().is_none(), "a second job is told that one runs");
        // Asking takes nothing: the holder still holds it, and asking again says the same.
        assert!(job_running(&models) && job_running(&models));
        assert!(job_lock(&models).unwrap().is_none());
        drop(held);
        // The lock is the open file description's, and the file is opened
        // close-on-exec: a child another test forks at this moment holds a
        // copy of it until its exec, and the lock goes with the last copy.
        // Waited for, with a deadline no runner reaches.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while job_running(&models) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!job_running(&models), "the lock goes with the file");
        let again = job_lock(&models).unwrap();
        assert!(again.is_some() && job_running(&models));
        drop(again);
        // The lock's file is no model's directory and no file of a model.
        assert!(CATALOGUE.iter().all(|m| m.id != JOB_LOCK_FILE && m.file != JOB_LOCK_FILE));
        std::fs::remove_dir_all(models.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_uptime_is_read_from_the_kernel() {
        // On Linux the clock runs; a second call is not earlier.
        let (first, second) = (uptime_secs(), uptime_secs());
        assert!(second >= first);
        if Path::new("/proc/uptime").exists() {
            assert!(first > 0);
        }
    }
}
