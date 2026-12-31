# Recommended Models for OpenAI-Compatible Providers

**Status:** The OpenAI-compatible presets (Ollama, LM Studio) are stable. The rows marked vetted are operator-vetted as full-toolset-capable (the README header callout lists the same picks), and the others are under evaluation or pending; operator-overridable at wizard time.

The wizard's selector reads `GET /v1/models` from the configured server, so any pulled (Ollama) or loaded (LM Studio) model is selectable regardless of what's listed here.

This page is about models on a server of your own, on another host. The models that run on the embraOS machine itself are the native models, which are experimental and have a page of their own: [NATIVE-MODELS.md](../OPERATIONS/NATIVE-MODELS.md).

## The test fleet

| Host | Server | Memory |
|---|---|---|
| M1 Mac Mini | Ollama | 16 GB unified |
| Mac Studio M4 Max | LM Studio and Ollama | 128 GB unified |
| x86_64 server (Ubuntu 24.04), AMD Ryzen 7 5800X: 8 cores, 16 threads | Ollama | 128 GB DDR4 system memory; NVIDIA RTX 3080 Ti, 12 GB of VRAM; GGUF builds of the smaller models on x86_64 and NVIDIA, outside the roster below |

The table says which *server* runs where, not that every model fits on every host; the fit is under each table below.

---

## Vetted Models

**Why the list is short.** MoE models need a minimum active-parameter count for honest instruction-following: below ~27–49B active they become confabulation-prone under complex multi-step protocols, with enough stored knowledge to sound authoritative and not enough working memory to track what they have done. A dense model has no total/active split, so its parameter count is honest. Both vetted picks are dense: Qwen3.6 27B and Qwen3.8 27B (27B = 27B active).

**The picks.** **Qwen3.8 27B** is the current recommendation, and its BF16 build on Ollama, `qwen3.8:27b-mlx-bf16`, is the preferred one (the operator's choice). **Qwen3.6 27B** remains vetted and fully supported; an instance that works needs no migration. Each was vetted against the complete tool surface of its day, not a subset: Qwen3.6 27B with 95 tools, Qwen3.8 27B with 116 (127 today). Qwen3.8 27B works on Ollama and on LM Studio.

### Local (Ollama / LM Studio)

| Server | Model | Tag | Size | Context | Effort sent (default) | Status |
|--------|-------|-----|------|---------|-----------------------|--------|
| Ollama | Qwen3.8 27B (dense, 8-bit) | `qwen3.8:27b-mxfp8` | 32GB | 256K | `xhigh` | vetted |
| Ollama | Qwen3.8 27B (dense, BF16) | `qwen3.8:27b-mlx-bf16` | 56GB | 256K | `xhigh` | vetted, preferred |
| Ollama | Qwen3.6 27B (dense, 8-bit) | `qwen3.6:27b-mxfp8` | 30GB | 256K | none (thinking on) | vetted |
| Ollama | Gemma 4 12B (dense, 8-bit) | `gemma4:12b-mxfp8` | 13GB | 256K | none (thinking on) | under evaluation |
| Ollama | Gemma 4 31B (dense, 8-bit) | `gemma4:31b-mxfp8` | 34GB | 256K | none (thinking on) | under evaluation |
| Ollama | Nemotron 3.5 Super 120B (MoE, 12B active, NVFP4 MLX) | `nemotron-3.5-super:120b-a12b-nvfp4` | 80GB | 1M | none (thinking on) | under evaluation |
| Ollama | Qwen3.8 Flash Next 125B (MoE, 6B active, NVFP4 MLX) | `qwen3.8-flash-next:125b-mlx` | 105GB | 256K | `xhigh` | under evaluation |
| Ollama | Inkling 2 Mini 26B (MoE, 3.4B active, looped, NVFP4 MLX) | `inkling-2-mini:26b-a5b-nvfp4` | 20GB | 1M | none (`high`) | under evaluation |
| Ollama | Qwen4 35B-A3B (MoE, 3B active, NVFP4 MLX) | `qwen4:35b-a3b-nvfp4` | 36GB | 1M | `xhigh` | under evaluation |
| Ollama | Muse Glimmer 1.5 30B (dense, NVFP4 MLX) | `muse-glimmer-1.5:30b-nvfp4` | 19GB | 1M | none (thinking on) | under evaluation |
| Ollama | Muse Glimmer 1.5 30B (dense, BF16 MLX) | `muse-glimmer-1.5:30b-mlx-bf16` | 65GB | 1M | none (thinking on) | under evaluation |
| Ollama | Bonsai 2 27B (dense, ternary, GGUF) | `bonsai-2:27b` | 8.3GB | 256K | `xhigh` | under evaluation |
| LM Studio | Qwen3.8 27B (dense, 8-bit) | `qwen/qwen3.8-27b` | 30GB | 256K | `xhigh` | vetted |
| LM Studio | Qwen3.8 27B (dense, BF16) | `mlx-community/Qwen3.8-27B-bf16` | 55GB | 256K | `xhigh` | vetted |
| LM Studio | Qwen3.6 27B (dense, 8-bit) | `qwen/qwen3.6-27b` | 30GB | 256K | none (thinking on) | vetted |
| LM Studio | Nemotron 3.5 Super 120B (MoE, 12B active, NVFP4 MLX) | `nativ-community/NVIDIA-Nemotron-3.5-Super-VL-120B-A12B-NVFP4` | 80GB | 1M | none (thinking on) | pending |

- **Builds.** Every Ollama row but `bonsai-2:27b` is an MLX build, which the Macs run. The library marks each MLX, and each tag's registry config gives `model_format` `safetensors`. `bonsai-2:27b` has no MLX build: it is the maker's GGUF file, which Ollama runs through its llama.cpp runner on a Mac as on any other host (`"runner": "llamacpp"` in its registry manifest). The Qwen 27B and Gemma rows are 8-bit (`-mxfp8`) and BF16 (`-mlx-bf16`) builds. A bare `-mlx` tag — `qwen3.8:27b-mlx`, `qwen3.6:27b-mlx`, `gemma4:12b-mlx`, `gemma4:31b-mlx`, `qwen3.8-flash-next:125b-mlx` — is 4-bit: each is the same build as its `-nvfp4` tag (`file_type` `nvfp4`; the library lists one digest for the two). The plain tag of each Qwen and Gemma model (`gemma4:12b`, `qwen3.8:27b`, …) lists both builds, and a pull takes one by platform: the MLX build on an Apple Silicon Mac, the GGUF build anywhere else (`runnerPreferences` in Ollama's `manifest/manifest.go`). So a plain tag such as `gemma4:12b` is a GGUF build on the x86_64 server, and a plain Qwen or Gemma tag on a Mac is the 4-bit build. The plain `inkling-2-mini` tag lists two builds too: on a Mac the build of `inkling-2-mini:26b-a5b-nvfp4` (the same configuration and layers), anywhere else the GGUF build `inkling-2-mini:26b-a5b-iq4_NL` (19GB). `inkling-2-mini:26b-a5b-nvfp4` keeps the precision the model was trained and shipped in (the library's page): the experts in NVFP4, those of the last four layers in MXFP8, the rest in BF16 (`hf_quant_config.json` in the tag; its registry config names no `file_type`). `qwen4:35b-a3b-nvfp4` is a build of mixed precision from the maker's BF16 weights (`hf_quant_config.json` in its tag): the routed experts and the n-gram embedding table in NVFP4; the shared experts, the hyper-connections, the token embeddings and most of the attention layers' projections in MXFP8; the gates, the sparse attention's query, key and value projections and the vision tower as the maker's. The library gives the plain `qwen4` tag as 36GB to 37GB, the sizes of this build and of the GGUF build `qwen4:35b-a3b-q4_K_M`, and the registry hands a request that names no platform the GGUF build. `muse-glimmer-1.5:30b-nvfp4` is Muse Glimmer 1.5's 4-bit MLX build (`file_type` `nvfp4` in its registry config), and `muse-glimmer-1.5:30b-mlx-bf16` keeps the maker's BF16 weights. The plain `muse-glimmer-1.5:30b` tag lists an MLX build and the maker's own Q4_K GGUF file, the library's `muse-glimmer-1.5:30b-q4_K` (the same layers in the registry), and a pull takes one by platform; the rows name the MLX builds' own tags. Each of the three builds named here carries the maker's draft model for speculative decoding beside the model (`draft` in its registry config). On LM Studio, `mlx-community/Qwen3.8-27B-bf16` is a Hugging Face repository, not a build of the catalog model `qwen/qwen3.8-27b`, whose builds stop at 8-bit; LM Studio names it `qwen3.8-27b`. `nativ-community/NVIDIA-Nemotron-3.5-Super-VL-120B-A12B-NVFP4` is a Hugging Face repository too: an MLX conversion of NVIDIA's NVFP4 release (`base_model` in its model card). The `RUNNER` column of `ollama ps` shows which build is loaded. On a GGUF build, Ollama drops a session's oldest messages to fit the context window without an error ([Ollama](#ollama-mac-mini-mac-studio-x86_64-server) under Server Configuration).
- **Figures.** Sizes and context lengths are the Ollama library's own for the tags listed, as read in October 2026, in November 2026 for `inkling-2-mini:26b-a5b-nvfp4` and in December 2026 for `qwen4:35b-a3b-nvfp4` and the Muse Glimmer 1.5 and Bonsai 2 tags. `bonsai-2:27b`'s 8.3GB is the model file and its image file together (7.6GB and 0.6GB). For `nemotron-3.5-super:120b-a12b-nvfp4`, the library shows no context; 1M is the model's own (`max_position_embeddings` 1,048,576 in the tag's `config.json`). The LM Studio sizes are the weights: 29.5 GB each for the 8-bit MLX builds (`lmstudio-community/Qwen3.8-27B-MLX-8bit` and `…/Qwen3.6-27B-MLX-8bit`), 54.7 GB for `mlx-community/Qwen3.8-27B-bf16`, whose `config.json` gives a context of 262,144, and 80.2 GB for `nativ-community/NVIDIA-Nemotron-3.5-Super-VL-120B-A12B-NVFP4`, whose `config.json` gives 1,048,576.
- **Gemma 4.** 12B and 31B are dense; the family's MoE is the `gemma4:26b` tag (25.2B total, 3.8B active), below the active-parameter threshold above. The two Gemma 4 rows, the 8-bit builds, are under evaluation by the operator and not yet vetted against the tool surface.
- **Qwen3.8 Flash Next.** A MoE: 125B total, 6B active per token (512 experts, 10 routed and 1 shared), with a 51B n-gram embedding table besides, below the active-parameter threshold above; the first open-weight model on the architecture of Qwen4, with text and image input, 256K context (1M with YaRN), thinking on by default and `reasoning_effort` `low|medium|xhigh`, so the brain's `qwen3.8` family rule sends it `xhigh` (the library's model page). The library's MLX builds are the 4-bit `-mlx`/`-nvfp4` (105GB) and `-mlx-bf16` (360GB); there is no 8-bit MLX build. The row is under evaluation by the operator and not yet vetted against the tool surface.
- **Nemotron 3.5 Super.** A MoE: 120B total, 12B active per token, below the active-parameter threshold above. The Ollama tag needs Ollama 0.40.5 or later (`requires` in its config); that row is under evaluation by the operator and not yet vetted against the tool surface. The LM Studio row is pending: the build does not load yet, because LM Studio's MLX runtime 1.13.1 (mlx-vlm 0.7.3) has no package for its architecture, `nemotron_h_omni` ([benchmark](NEMOTRON-VS-QWEN3.8-BENCHMARK.md#lm-studio-notes)). The brain sends it no level, and its chat template turns thinking on when nothing sets it (`enable_thinking` defaults to true).
- **Inkling 2 Mini.** A MoE: 26.4B total and 3.4B active per token (8 of 128 experts), and a looped transformer: its middle 12 of 24 layers run three times per token, and with the two extra passes the maker counts 5.4B effective active parameters, the `a5b` of the tag ([its model card](https://thinkingmachines.ai/model-card/inkling-2-mini/)). Either count is below the active-parameter threshold above. Text and image input, 1M context, and thinking at one of seven levels ([Reasoning effort](#reasoning-effort)). The tag needs Ollama 0.40.17 or later (`requires` in its config). The model is licensed under Apache 2.0 and comes with its maker's [Model Acceptable Use Policy](https://thinkingmachines.ai/model-acceptable-use-policy/). It is also one of the native models (experimental), from this project's own conversion ([NATIVE-MODELS.md](../OPERATIONS/NATIVE-MODELS.md)). The Ollama row is under evaluation by the operator and not yet vetted against the tool surface.
- **Qwen4 35B-A3B.** A MoE: 35B total and 3B active per token (256 experts, 8 routed and 1 shared), with a 20B n-gram embedding table and a 2B multi-token prediction head besides ([its model card](https://huggingface.co/Qwen/Qwen4-35B-A3B)), below the active-parameter threshold above. Text and image input, 1M context, thinking on by default, at one of three levels or off ([Reasoning effort](#reasoning-effort)). The tag needs Ollama 0.40.21 or later (`requires` in its config). The model is licensed under Apache 2.0. It is also one of the native models (experimental), from this project's own conversion ([NATIVE-MODELS.md](../OPERATIONS/NATIVE-MODELS.md)). The Ollama row is under evaluation by the operator and not yet vetted against the tool surface.
- **Muse Glimmer 1.5.** Meta's model: dense, 29.6B parameters with a 1.8B vision encoder among them, 52 layers of which 39 attend to a window of 2,048 tokens and 13 to the whole prompt ([its model card](https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B)). Text and image input, 1M context, and thinking at one of four levels, `xhigh` when none is named ([Reasoning effort](#reasoning-effort)). The tags need Ollama 0.40.25 or later (`requires` in their config). The model is licensed under Apache 2.0 and comes with Meta's [Muse Glimmer Usage Policy](https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B/blob/main/USAGE_POLICY.md); its model card says it is not intended to be downloaded or used by anyone under 18. It is also one of the native models (experimental), from Meta's own four-bit GGUF files and, at BF16, from this project's own conversion ([NATIVE-MODELS.md](../OPERATIONS/NATIVE-MODELS.md)). The rows are under evaluation by the operator and not yet vetted against the tool surface.
- **Bonsai 2.** Prism ML's ternary build of Qwen3.8 27B: its language weights are −1, 0 or +1 with one scale for each group of 128, stored in a rotated basis, and the architecture is Qwen3.8 27B's unchanged ([its model card](https://huggingface.co/prism-ml/Ternary-Bonsai-2-27B-gguf)). Text and image input and 256K context. The tag is the maker's `Q2_0` file and its image file byte for byte, and needs Ollama 0.40.6 or later (`requires` in its config). Ollama renders it with its `qwen3.8` renderer (`renderer` in its config), so its levels are Qwen3.8's, and the brain sends it what it sends a Qwen3.8 build: `xhigh`, and the reasoning of its earlier turns. The model is licensed under Apache 2.0, built from Qwen3.8 27B. The row is under evaluation by the operator and not yet vetted against the tool surface.
- **Fit.** The 27B tags and `gemma4:31b-mxfp8` need more than the Mac Mini's 16 GB of unified memory and run on the Mac Studio; whether `gemma4:12b-mxfp8` (13GB) fits the Mac Mini is not known (the 4-bit `gemma4:12b-mlx`, 7.7GB, does). `qwen3.8-flash-next:125b-mlx` needs 105GB and fits the Mac Studio alone. `nemotron-3.5-super:120b-a12b-nvfp4` needs 80GB, more than the Mac Mini or the x86_64 server's GPU holds; it fits the Mac Studio. `inkling-2-mini:26b-a5b-nvfp4` needs 20GB, more than the Mac Mini's 16 GB (the library's page asks for a Mac with 32GB or more); it fits the Mac Studio. `qwen4:35b-a3b-nvfp4` needs 36GB, more than the Mac Mini's 16 GB or the x86_64 server's GPU holds; it fits the Mac Studio. `muse-glimmer-1.5:30b-nvfp4` needs 19GB and `muse-glimmer-1.5:30b-mlx-bf16` 65GB, more than the Mac Mini's 16 GB; both fit the Mac Studio. Whether `bonsai-2:27b` (8.3GB) fits the Mac Mini is not known. The LM Studio build of Nemotron 3.5 Super is the size of its Ollama tag, and does not load (above). On the x86_64 server, the GGUF build of the plain `gemma4:12b` tag, outside the roster, loads entirely onto the 12 GB GPU at 4,096 tokens, and at the 64000 tokens it needs with the settings under [Ollama](#ollama-mac-mini-mac-studio-x86_64-server), a `q8_0` cache among them: `ollama ps` shows `100% GPU`, and `nvidia-smi` 9,394 of 12,288 MiB in use.
- **Effort.** The column is what the brain sends as `reasoning_effort` while `/effort` is unset, and in parentheses what the server then uses. The brain sends `xhigh`, the top of Qwen3.8's levels, to every Qwen3.8 row, the Flash Next row included since its levels are the same three, and to the Bonsai 2 row, a build of Qwen3.8 27B on its chat template (`reasoning_effort_for_model` in `crates/embra-brain/src/provider/openai_compat/mod.rs`). It sends `xhigh` to the Qwen4 35B-A3B row as well, the top of that model's three levels, above the `high` its model card runs at when nothing is sent. It sends nothing to the other local rows, which then think at the server's default: Ollama uses the model's `thinking.default` from `/api/show` ([docs.ollama.com/capabilities/thinking](https://docs.ollama.com/capabilities/thinking)), and LM Studio the model's own field. For Qwen3.6, Gemma 4 and Nemotron that is their highest setting, thinking on (on LM Studio, Enable Thinking on for Qwen3.6). For Inkling 2 Mini it is `high`, below its `xhigh` and `max`. For Muse Glimmer 1.5 it is `xhigh`, its highest: Ollama's renderer writes the strength `xhigh` names when nothing is sent (`model/renderers/glimmer15.go`). Ollama's own default for Qwen3.8 is `medium` (`server/model_thinking.go`), and for Bonsai 2, which Ollama renders as Qwen3.8; it applies to a level the model does not list, such as `high` or `max`. On LM Studio, Qwen3.8's catalog field Reasoning Effort defaults to `xhigh` and sets the chat template's `reasoning_effort`; a level in the request replaces it, a value set in LM Studio included (with the field at `low` and `/effort` unset, the prompt read `Reasoning effort is set to xhigh`). `/effort` changes the catalog build's level: with `/effort low`, the prompt LM Studio formatted for `qwen/qwen3.8-27b` read `Reasoning effort is set to low`, and `xhigh` again once the level was set back (`lms log stream --filter input`). `mlx-community/Qwen3.8-27B-bf16` is not a catalog build; its chat template's own default is `xhigh` (`reasoning_effort|default('xhigh')`). LM Studio's native API refuses a reasoning setting for it (`Model 'qwen3.8-27b' does not expose reasoning configuration`, seen in the [benchmark](NEMOTRON-VS-QWEN3.8-BENCHMARK.md)). The `reasoning_effort` the brain sends is accepted and dropped: with `/effort low`, its prompt still read `Reasoning effort is set to xhigh` (the same check). So this build runs at `xhigh` whatever is sent. The levels are under [Reasoning effort](#reasoning-effort).

### Benchmark on the Mac Studio

[NEMOTRON-VS-QWEN3.8-BENCHMARK.md](NEMOTRON-VS-QWEN3.8-BENCHMARK.md) measures Nemotron 3.5 Super and the four Qwen3.8 rows on the Mac Studio, with the 4-bit `qwen3.8:27b-mlx` beside them (Ollama 0.40.6, LM Studio 0.4.12). The task is an overview of a document of 32K, 128K or 256K tokens, with thinking off and at the model's highest level. It does not test tool use.

- **Nemotron 3.5 Super against Qwen3.8, both 4-bit on Ollama.** Nemotron read the prompt 2.0–2.6× faster and generated 1.2–1.8× faster with thinking on; a 256K answer took 16.6 minutes against 40.8. Each named 41 of the 256K document's 42 modules.
- **Qwen3.8 at 4, 8 and 16 bits on Ollama.** At 32K with `xhigh` it generated 39.7, 23.4 and 17.1 tokens/s. At 256K it peaked at 64, 76 and 98 GiB from a fresh session; the Mac's GPU limit is 107.5 GiB. The 4-bit build reasoned less: a median of 5,518 characters, against 10,496 to 15,942 for the 8- and 16-bit builds on either server (five samples each, p = 0.04).
- **Ollama against LM Studio.** With the same BF16 model weights, Ollama generated 1.7–2× faster: it runs Qwen3.8's MTP draft head, which neither LM Studio build carries. LM Studio read prompts 2–7% faster and peaked at 106 GiB at 256K. At 128K and 256K, LM Studio reasoned 6–11× longer than Ollama (one sample each), and at 256K its 8-bit build spent the whole 16,384-token output cap without answering.
- **The window holds the whole turn.** The 256K document left Qwen3.8 about 14,500 of its 262,144 tokens for thinking and the answer.

One setting differs from the brain's requests. On Ollama, the benchmark used the native `/api/chat` with each model's own sampling; through the OpenAI-compatible endpoint the brain uses, every model runs at `temperature` and `top_p` 1.0 ([Server Configuration](#server-configuration)). The benchmark ran Qwen3.8 at `xhigh`, the level the brain sends it on both servers (the Effort column).

### Ollama Cloud

A `:cloud` tag is served by ollama.com through the local Ollama daemon, so it reaches embraOS through the Ollama preset like any pulled model: nothing to fit in local memory, and nothing local about the inference either. The active-parameter rule above applies the same way. DeepSeek V4.1 Flash is the exception: with 8B active in prefill and 16B in decode it is below the rule, and the operator vetted it. It is the preferred pick, in part because it takes image input, which V4 Pro does not.

| Model | Tag | Parameters | Context | Input | Effort sent (default) | Status |
|---|---|---|---|---|---|---|
| DeepSeek V4 Pro | `deepseek-v4-pro:cloud` | 1.6T total, 49B active (MoE) | 1M | text | `max` | vetted |
| DeepSeek V4.1 Flash | `deepseek-v4.1-flash:cloud` | 763B total; 8B active in prefill, 16B in decode (MoE) | 1M | text, image | `max` | vetted, preferred |
| GLM 5.4 | `glm-5.4:cloud` | 744B | 1M | text, image | `max` | under evaluation |
| Kimi K3.1 Pro | `kimi-k3.1-pro:cloud` | 2.8T (MoE) | 1M | text, image | `max` | under evaluation |
| Ergo | `ergo:cloud` | 1.1T | 1M | text | none (thinking on) | under evaluation |

Figures are the Ollama library's, as read in October 2026 for the two DeepSeek models and in December 2026 for the other three. `deepseek-v4.1-flash:cloud`, `glm-5.4:cloud` and `kimi-k3.1-pro:cloud` take image input. The brain sends `reasoning_effort: max`, the top of each model's levels, to the four that list levels. ollama.com's own defaults are `low` for `deepseek-v4-pro:cloud`, `high` for `deepseek-v4.1-flash:cloud` and `max` for `glm-5.4:cloud` and `kimi-k3.1-pro:cloud` (its `/api/show`). `ergo:cloud` lists no levels: its thinking is on, and the brain sends it no level. `/effort` sets a level for the four that list levels (see [COMMAND-REFERENCE.md](../OPERATIONS/COMMAND-REFERENCE.md)).

---

## Server Configuration

The request is the same for both servers. embra-brain sends the model, the messages, the tool manifest with `tool_choice: "auto"`, `stream`, `stream_options` with `include_usage` (the server then says the request's size in one more chunk after the reply), and `reasoning_effort` where `/effort` set a level or the brain has one of its own for the model, as the Effort column above says (`crates/embra-brain/src/provider/openai_compat/wire.rs`). In a session that a Qwen3.8, Bonsai 2 or 2.5, Qwen4 or Inkling 2 Mini build leads, each earlier answer also carries what the model reasoned before it, as the message's `reasoning`: both servers hand it to the model's chat template, and these models' templates write it into the prompt (`keeps_reasoning` in `crates/embra-brain/src/provider/openai_compat/mod.rs`). Every other model is sent its earlier answers alone; Qwen3.6's, Gemma 4's and Nemotron's templates write reasoning only after the operator's last message. It sends no sampling parameters, no chat-template settings, no `think` flag and no `num_ctx`. Everything else, the context length included, is the server's own per-model configuration. One exception: Ollama's OpenAI-compatible endpoint sets `temperature` and `top_p` to 1.0 when a request sends none, and the request's options override the model's own (`FromChatRequest` in `openai/openai.go`, `modelOptions` in `server/routes.go`, v0.40.7). So on Ollama, Qwen3.8 and Qwen3.6 run at `top_p` 1.0 rather than the 0.95 their tags ship with, and Nemotron at `temperature` 1.0 and `top_p` 1.0 rather than Ollama's defaults of 0.8 and 0.9.

### LM Studio (Mac Studio)

Per-model load config in LM Studio's "My Models":

```
Context length:        262144
```

The preset `embraOS_Qwen3.8-27B` in [`LOCAL_MODEL_SETTINGS/LM-Studio-Examples/`](LOCAL_MODEL_SETTINGS/LM-Studio-Examples/) pins the three prediction settings that matter for a tool-calling session. Import it in "My Models", then select it for the model. It carries no load settings; the load configuration above stays as it is.

| Setting | Value | Why |
|---|---|---|
| `contextOverflowPolicy` | `stopAtLimit` | The server stops at the context limit instead of truncating the prompt. A truncation drops part of the tool manifest or the history without a word. |
| `repeatPenalty` | `1` | The penalty on repeated tokens is off. Tool-call JSON and code repeat tokens by nature. |
| `minPSampling` | `0` | Min-p sampling is off. |

### Ollama (Mac Mini, Mac Studio, x86_64 server)

**Recommended GGUF model settings.** Three environment variables on the Ollama server, set together:

```
OLLAMA_CONTEXT_LENGTH=64000     # at least 64000, Ollama's own figure for agents; the brain warns below it
OLLAMA_FLASH_ATTENTION=1        # depending on the age and number of GPUs you are running, this can be left unset and Ollama will auto-configure
OLLAMA_KV_CACHE_TYPE=q8_0       # halves the cache's memory against f16, Ollama's default; needs flash attention
```

An MLX build, which is what the Macs run, takes none of the three: Ollama passes `OLLAMA_FLASH_ATTENTION` and `OLLAMA_KV_CACHE_TYPE` only to llama-server, its GGUF runner (`llm/llama_server.go`), and `OLLAMA_CONTEXT_LENGTH` changes only the figure `ollama ps` shows (the window table below).

| Where Ollama runs | How to set them |
|---|---|
| macOS, the Ollama application | `launchctl setenv OLLAMA_CONTEXT_LENGTH 64000`, one command per variable, then restart Ollama |
| Linux, the systemd service | `systemctl edit ollama.service`, one `Environment="OLLAMA_CONTEXT_LENGTH=64000"` line per variable under `[Service]`, then `systemctl daemon-reload` and `systemctl restart ollama` |

Then check `ollama ps`: the `CONTEXT` column is the window the model is loaded with, and the `PROCESSOR` column says where it sits. A window that does not fit in VRAM moves part of the model to the CPU. The variables and their values are Ollama's own ([docs.ollama.com/faq](https://docs.ollama.com/faq), [docs.ollama.com/context-length](https://docs.ollama.com/context-length)).

**Why the server sets the window.** The brain reaches Ollama through its OpenAI-compatible endpoint, which has no field for the context length (Ollama's OpenAI-compat note: `"The OpenAI API does not have a way of setting the context size"`; `num_ctx` is not a field there, per [`ollama#7063`](https://github.com/ollama/ollama/issues/7063)). What the window is depends on the build:

| Build | Which tags | The window | A request past it |
|---|---|---|---|
| MLX | every local Ollama tag above but `bonsai-2:27b`; a plain tag pulled on an Apple Silicon Mac | the model's own maximum: 256K for the Qwen3 and Gemma tags, 1M for the Nemotron, Inkling 2 Mini, Qwen4 and Muse Glimmer 1.5 tags; `OLLAMA_CONTEXT_LENGTH` and the default change only the figure `ollama ps` shows | refused (HTTP 400); Ollama never trims an MLX request |
| GGUF | a plain tag pulled anywhere else, such as `gemma4:12b` on the x86_64 server; `bonsai-2:27b` everywhere | `OLLAMA_CONTEXT_LENGTH`; or a Modelfile's `PARAMETER num_ctx`, which overrides it; or else Ollama's default from the GPU memory it detects: 4,096 tokens under 24 GiB, 32,768 from 24 to 48 GiB, 262,144 from 48 GiB; never more than the length the model was trained for | its oldest messages are dropped without an error; when it does not fit even then, Ollama 0.40.25 refuses it (HTTP 400) and an earlier Ollama cuts it |

The server logs its default at startup as `vram-based default context`; on the x86_64 server, `total_vram="11.6 GiB" default_num_ctx=4096`. The tool list the brain sends is about 107 KB of JSON, about 27,000 tokens, so the 4,096 default cannot hold even the tools, and Ollama trims every request to fit, or refuses it as Ollama 0.40.25 does ([below](#when-a-session-outgrows-the-context-length)).

**The brain checks the window.** Every 5 minutes the provider probe reads Ollama's `/api/ps`, the list of loaded models behind `ollama ps`, and for an MLX build `/api/show` as well, the model's own metadata. A cloud model is never loaded on the server: of one it reads `/api/show` alone.

- **The warning.** When a GGUF model is loaded with a window below 64000 tokens, the probe says so once. The notice is critical when the window cannot hold even the tool list, and normal otherwise. It says so once more when the window is fixed.
- **Where it shows.** `/status` shows the reading as `provider.context_window`, and the provider pill's tooltip says it.
- **What never warns.** An MLX build and a cloud model.
- **When the window is not read.** The probe reads the window while the model is loaded: at its rounds, five minutes apart, and once more right after a call that completes while none is read, or whose request is larger than the window that was read. It reads nothing behind a proxy that blocks `/api/ps`, or from an Ollama too old to report the window. Of an MLX build or a cloud model it reads no figure behind a proxy that blocks `/api/show`, or where the answer names no context length.
- **When the remedy does not help.** A Modelfile's `PARAMETER num_ctx` overrides `OLLAMA_CONTEXT_LENGTH`. Ollama also caps the window at the length the model was trained for.

### When a session outgrows the context length

Every turn replays the whole session: the system prompt, the history with each earlier turn's tool calls and their results, the turn's attachments and the turn's own tool results. A session so grows by what its tools return. No message is trimmed on the brain's side, and no `num_ctx` is sent; the server's context length is the limit a request meets. The attachments of earlier turns have a ceiling of their own (20 images or 16 MiB of them, and 256 KiB of text files, the newest kept): one past it goes as a line that names its path. A session's history holds at most 16 MiB: a turn that does not fit is not saved, and the console says so and names the way on. At the context length a server either refuses the request, and the brain says so, or trims it, and nobody is told.

| Server | At the limit | What the operator sees |
|---|---|---|
| LM Studio with the preset | Refuses: the stream opens and answers inside it with one error frame, then closes. | `Brain error: the model server answered with an error: Input does not fit in context length. The input has 359277 tokens, but the context length only supports 262144 tokens.` On LM Studio's llama.cpp engine the frame quotes that engine's own refusal instead: `Engine protocol predict request returned 400:` and `request (N tokens) exceeds the available context size (M tokens), try increasing it`. The turn ends there. The operator's message and the reply so far are saved, and the saved reply ends with `(response interrupted by a failed model call)`, or is `(turn interrupted by a failed model call)` when nothing had been written. |
| Ollama, an MLX build | Refuses: HTTP 400 before any stream opens (`input length (N tokens) exceeds the model's maximum context length (M tokens)`; `mlxrunner/pipeline.go` in Ollama's source). | `Brain error: HTTP 400:` with the server's message. The turn ends there, with the same marker. |
| A native model (experimental) | Refuses: HTTP 400 before any stream opens. llama.cpp's server never trims a request. | `Brain error: HTTP 400:` with the sizes in a sentence: `the request is N tokens and the native model is loaded with a context window of M. /native context <tokens> loads it with a larger one, which takes more memory; or continue in a new session (/new <name>)`. The turn ends there, with the same marker. |
| Ollama, a GGUF build | Trims. First the oldest messages go, keeping the system prompt and the latest message, logged at debug level only (`truncating input messages which exceed context length`, with `OLLAMA_DEBUG=1`). If the system prompt, the tool list and the latest message still do not fit, Ollama 0.40.25 refuses the request with HTTP 400 (`the prompt is longer than the context length currently available to the model; shorten the prompt, adjust the context length in settings, or use a model with a longer context length`), where an earlier Ollama cut the prompt itself: the first few tokens and the last ones, about half the window in all, logged at WARN (`truncating input prompt`; `server/prompt.go` and `llm/llama_server.go` in Ollama's source). | Nothing while it trims: the model answers from what is left and the turn ends normally. For the refusal, `Brain error: HTTP 400:` with the server's message, and the turn ends there with the same marker. |

**An answer that runs into a limit is ended by the server.** Ollama, and LM Studio with the preset above, stop it at the end of the context length, and either at a limit set there; embraOS sends none. What came of the reply is kept, and a notice says that the server ended it at a length limit of its own.

**A refused turn stays refused.** The brain logs the refusal at ERROR, and inside a tool loop the sizes of the results that went out with the refused call. The history only grows, so continue in a new session (`/new <name>`; the knowledge graph and the memories are shared). In an epoch (embraOS-Epoch-Swarm, experimental) `/swarm roll auto` does that for the epoch's session: at a share of the context length, and when a request is refused for its size ([Epoch Swarm](../OPERATIONS/EPOCH-SWARM.md)).

**The web console shows how full a session is.** The strip's `CTX` meter is the size of the open session's last request as the server counted it, as a share of the context length the model is loaded with ([Operation](../OPERATIONS/OPERATION.md)). Ollama and LM Studio are asked for the count with every request (`stream_options.include_usage`), and the server of a native model says it unasked. An MLX build's context length is the model's own maximum, and the figure `ollama ps` shows for one is not that: the probe reads it from Ollama's `/api/show` (`model_info`, `<architecture>.context_length`) once the model is loaded, and what the server names when it refuses a request stands before that figure. A cloud model's context length is the model's own maximum too ([Ollama's documentation](https://docs.ollama.com/context-length)), read the same way from the first probe on. On a GGUF build under Ollama the count is of what Ollama kept: a session it trims reads under the whole window, however long the session is.

**A trimmed session loses its earlier turns with no error anywhere, and under an earlier Ollama its identity and its tools too.** The brain sees the window Ollama loaded and warns about a short one ([above](#ollama-mac-mini-mac-studio-x86_64-server)), but it does not see each trim. At the 4,096-token default no request fits, because the tool list alone does not: Ollama 0.40.25 refuses each one (the row above), and an earlier Ollama cuts each one to about half the window, the first few tokens and the last ones (its log says `truncating input prompt`, with the sizes). A request cut so leaves the model without its identity, most of its tools and, in a tool loop, the operator's own message.

**Turn silent trimming off.** Use a server that refuses: Ollama's MLX builds, or LM Studio with the preset (`contextOverflowPolicy: stopAtLimit`). Ollama has no server setting that turns trimming off for a GGUF build, and the OpenAI-compatible endpoint cannot ask for it per request (`truncate` is a field of Ollama's native `/api/chat` only). On a GGUF build:

- set `OLLAMA_CONTEXT_LENGTH` ([above](#ollama-mac-mini-mac-studio-x86_64-server)), so trimming starts only when a session outgrows a real window;
- read Ollama's log for trims: `truncating input prompt` appears at WARN, but a dropped message appears only with `OLLAMA_DEBUG=1`.

**What fills a session fastest** is a full `introspect` mid-session (a second copy of the sealed graph, ~70K tokens on a large graph) and a whole-file read of a dump. Read a dump in slices with `file_read`'s `offset` and `limit`, and feed one to a dynamic tool through `guardian_call`'s `data_file`, which never enters the context. Tool results stay in the session: a later turn replays the operator's message as it was sent, with what was recalled for it, and the turn's tool calls with their results (of a turn that was stopped or cut, its text and its marker).

### Reasoning effort

| Model | Levels |
|---|---|
| Qwen3.8, Bonsai 2 | `low`, `medium`, `xhigh` (`high` is not valid for these models) |
| Nemotron 3.5 Super | `medium` |
| Inkling 2 Mini | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| Qwen4 35B-A3B | `low`, `medium`, `high`, `xhigh`, `max` (the model's own are `low`, `high` and `xhigh`) |
| Muse Glimmer 1.5 | `low`, `medium`, `high`, `xhigh` |
| DeepSeek V4 Pro, DeepSeek V4.1 Flash, GLM 5.4 | `low`, `high`, `max` |
| Kimi K3.1 Pro | `low`, `medium`, `high`, `max` |
| Qwen3.6, Gemma 4, Ergo | none: thinking is on or off |

The levels are each server's own, as read in October 2026, for Inkling 2 Mini in November 2026 and for Qwen4 35B-A3B, Muse Glimmer 1.5, Bonsai 2, GLM 5.4, Kimi K3.1 Pro and Ergo in December 2026: Ollama's `/api/show`, from the model's renderer in Ollama's source; ollama.com's `/api/show` for the `:cloud` tags; LM Studio's model pages. Inkling 2 Mini's renderer (`model/renderers/inkling2.go`, v0.40.19) writes the level into the prompt as a number from 0 to 0.99, the same 0.99 for `xhigh` and `max`, and by its model card even the least level does not stop its reasoning; `/effort` takes five of the seven words, `low` to `max`. Qwen4's renderer (`model/renderers/qwen4.go`, v0.40.21) takes five words and writes one of the model's own three into the prompt: `medium` as `high`, `max` as `xhigh`, and `high` when none is sent. What the brain sends while no level is set, and the default the server then uses, is the Effort column of each table above.

Set a level with `/effort <level>` while the Ollama or LM Studio preset is active. The level is the active model's: each model keeps its own, and a switch brings back the new model's level, or its preset. The level is sent verbatim and the server validates it; Ollama runs a level the model does not list at the model's default ([docs.ollama.com/capabilities/thinking](https://docs.ollama.com/capabilities/thinking)). LM Studio applies the level to `qwen/qwen3.8-27b` and drops it for `mlx-community/Qwen3.8-27B-bf16`, which stays at `xhigh` (the Effort note above). `/effort` warns when a level is outside the set the brain knows for the model (`known_effort_ladder`), and when it knows no levels for the model and would send it none by itself. Unset (the default), the brain sends `max` to the four `:cloud` models that list levels and `xhigh` to Qwen3.8, Bonsai 2 and Qwen4, the top of each one's levels, `high` to gpt-oss, OpenAI's o1-mini, o1-preview, o3-mini, o3-pro and o4-mini, a `-thinking` build and DeepSeek-R1/R2, and no field to any other model; `/effort reset` clears the active model's level. See [COMMAND-REFERENCE.md](../OPERATIONS/COMMAND-REFERENCE.md).

### Bearer auth

Both servers accept bearer tokens but neither validates them by default:

- **Ollama:** front the daemon with a reverse proxy (nginx, Caddy) that validates `Authorization: Bearer …`
- **LM Studio:** set `LM_API_TOKEN` env var to the expected value before starting the server

embraOS's wizard prompts for an optional bearer; supply the same token the server is configured to accept. `Skip`, or `none` where the token itself is asked for, goes on without one, and no `Authorization` header is sent.

---

## Operator Override

The list is operator-overridable at wizard time. Switching models after the wizard is `/model` (the server's list as a selector) or `/model <name>`; `/provider --setup <ollama|lm_studio>` changes the endpoint and the bearer, and points either preset at any OpenAI-compatible server, local or hosted — vLLM, Together, Fireworks, OpenRouter: enter the base URL without `/v1` and the API key at the Bearer step; https endpoints keep their implicit 443.

---

## How Long embraOS Waits for a Local Model

A local model reads a long prompt in silence before the first byte of its
answer, and a slow one writes a long tool call in silence inside it. Neither
is a fault, and embraOS waits through both. The **model wait** is how long a
call waits while Ollama or LM Studio sends nothing: 120 minutes, unless you
set another. It holds for a native model (experimental) as well, where it
also bounds the wait while embrad starts the model server and while the
server reads the model's file.

- The clock starts when a request is sent, and starts again when the answer
  begins and at each piece of it. It bounds a silence, never the length of an
  answer.
- `/model-wait` shows it, `/model-wait <minutes>` sets it for both local
  presets and for a native model, and `/model-wait reset` goes back to 120 minutes. A change applies
  from your next message. `/provider` names the wait while a local preset is
  active.
- **Esc** ends a wait at any time: the request is dropped and its connection
  is closed.
- While a call waits, the web console says for how long once a minute has
  passed: `Embra is thinking (12 min)...` in the console, `thinking… 12 min`
  on the phone's page. The serial console's line carries no time.
- When the wait runs out the request is dropped, nothing is sent again, and
  the brain says so: `the model server sent nothing for 120 minutes before its
  answer began; the request was dropped`, or, for a silence inside an answer,
  `… in the middle of its answer; the connection was closed`. The turn is cut
  and saved as far as it got; `/continue` sends the call once more (see
  [OPERATION.md](../OPERATIONS/OPERATION.md), "When a turn is cut").
- The model wait is for a server that can be reached and is silent. A server
  that cannot be connected to is tried once more after a second, and so is one
  that answers with a 5xx error; then the brain says `could not connect to the
  model server at <host>`, with the cause. A request that got through is never
  sent again, since the server may be working on it: when the server can no
  longer be reached (its machine is off, the network is down), the connection
  itself notices in about half a minute, and the brain names it: `the model
  server at <host> gave no answer`, or `the connection to the model server was
  lost in the middle of its answer`.
- Anthropic, Gemini and OpenAI keep waits of their own, which no command changes.

---

## When a Reply Is the Rest of the Reasoning

A model's reasoning ends at the first tag that closes it. A model that writes that tag out inside its reasoning, because it quotes a text that holds one or thinks about chat formats, is cut off there, and the rest of what it thinks arrives as its reply. Ollama finds the tag by reading the text, so a model of any family can be cut this way there. LM Studio and a native model's server end a reasoning at the model's own token for the tag and pass a tag written out as text; a model that writes the tag as that token is cut on any server. A native model's server ends the reasoning of the catalogue's Qwen models and of Ternary Bonsai at the model's token that opens a tool call as well: one that writes that token while it reasons is cut there, and its visible text begins with the tag that opens a call.

embraOS reads the place between the reasoning and the visible text in every reply of these servers and of a native model. A text that is the rest of the reasoning is shown as reasoning and kept out of the reply and the session; in a turn's last reply it is shown once with a notice, none of it is saved, and `/continue` sends the call again. A cut that falls between two sentences is not recognised in a turn's last reply; in a reply that goes on to call a tool it is, where the text begins with chat markup. [OPERATION.md](../OPERATIONS/OPERATION.md), "When a reply is the rest of the model's reasoning", has the whole of it.

---

## If a Model Gets Stuck

Local models occasionally fall into reasoning loops — one streaming response
that goes on for hours (the tool-iteration cap doesn't apply; it counts tool
round-trips, not tokens, and the call itself fails only past 256 MiB as the
server sends them, about a million tokens). Interrupt it with **`/stop`** (console: press
**Esc** while the turn runs; mobile: the **■** button that replaces Send).
Generation stops immediately — the connection to the Ollama/LM Studio server
is severed — and the partial response stays in history marked as interrupted.
See [COMMAND-REFERENCE.md](../OPERATIONS/COMMAND-REFERENCE.md).

---

*Last updated: 2026-12-31.*