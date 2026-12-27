# call-me-voice

Your coding agent needs a decision, and you are not at the computer. It pings you on Discord, you join a voice channel, and you talk it through. The agent gets your decision and carries on.

- A helper does the talking: a small Claude without any tools. It knows only what the agent has told it, so it answers within a few seconds. It repeats your decision and waits for a clear yes.
- You can interrupt it, and you can ask it something. If it does not know the answer, it asks the agent.
- If you do not come, you get the question in writing, with buttons to answer it, to talk now, or to be rung again later.

It speaks English only, and one call at a time is possible.

## What you need

- A computer with macOS or Linux that is awake when you are to be rung. So far, real calls have only been tried on macOS 27 with Apple Silicon. On Linux, only the automatic tests have run. A call takes about 1 GB of memory.
- [Claude Code](https://code.claude.com), up to date and logged in. The helper runs on your plan.
- [Rust](https://rustup.rs) 1.89 or newer, CMake, and a C++ compiler. On a Mac, `xcode-select --install` brings the compiler.

## Setup

1. **A Discord server** that you own, with a text channel and a voice channel. The bot uses the first of each. It treats the owner of the server as you, and nobody else can answer.
2. **A bot** at <https://discord.com/developers/applications>:
   - Set "Install Link" to "None" under "Installation", then switch "Public Bot" off under "Bot". Otherwise others can add your bot to their servers. The program refuses to start if the bot is in more than one.
   - It needs no privileged intents.
   - Invite it with a link from the "OAuth2" page: scope `bot`, permissions View Channels, Send Messages, Connect and Speak.
3. **The bot's token.** On a Mac it goes into the keychain. This asks for it without showing it:

   ```bash
   security add-generic-password -U -a "$USER" -s call-me-discord -w
   ```

   On Linux, set `CALL_ME_DISCORD_TOKEN` in the environment that your agent runs in, for example from your password manager. Do not put it into a file of a project.

4. **The models and the program.** The voice is [Kokoro](https://huggingface.co/hexgrad/Kokoro-82M), the speech recognition is NVIDIA's [Parakeet](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3), and [Silero](https://github.com/snakers4/silero-vad) tells a voice from a noise. Together they take about 1 GB on the disk. In this folder:

   ```bash
   mkdir -p models && cd models
   curl -L https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2 | tar xj
   curl -L https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2 | tar xj
   curl -LO https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx
   cd .. && cargo build
   ```

   With Nix instead of Rust and CMake: `nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#cmake -c cargo build`

   The program looks for the models in this folder. If you move the folder, build again.

5. **Your agent** has to know about it. Put something like this into your `CLAUDE.md`, with the full path to this folder:

   ```markdown
   ## Reaching me
   If work stands still without my decision, ring me with `/path/to/call-me-voice/target/debug/call-me-voice`. Run each command in the background with the longest timeout.
   - `call "<one short sentence>" "<summary>" "<briefing>" "<option>" "<option>"`: the summary must make sense without a call, because I read it if I do not come. The briefing is all that the helper knows: the question, why it matters, the options, your recommendation, and facts that I may ask about.
   - It returns with my answer, or with a question of mine. Answer that at once with `tell "<answer>"`, which then waits again.
   - `wait` goes on waiting if a command was stopped. `end "<decision>"` closes the question if I have answered elsewhere.
   - Everything goes through Discord, so no secrets and no private data. For deleting, money and publishing you also need my yes in writing.
   ```

## Settings

All of them are optional. Put them into `settings.json` in this folder; git ignores the file.

```json
{
  "hours": [8, 18],
  "loudness": -23,
  "names": ["Ada", "Kubernetes"],
  "model": "sonnet"
}
```

- `hours`: when you may be pinged, every day. `[0, 24]` is always.
- `loudness`: how loud the bot speaks, in decibels. -33 is much quieter.
- `names`: names and special words that the speech recognition should prefer. It helps often, but not always.
- `model`: the Claude model of the helper.

## A call

```bash
target/debug/call-me-voice call "I have a question about the plan." \
  "The plan can start today or on Monday. Today is quicker, Monday is safer. I would take Monday." \
  "Shall the plan start today or on Monday? Today saves two days. On Monday the tests are ready. ..." \
  "Today" "Monday"
```

`call`, `tell` and `wait` return when there is something for the agent:

- `[decided in the call:] ...` and `[answered in writing:] ...`: the answer, with the whole talk below it
- `[no decision, the owner ended the call:] ...`: why, with the whole talk
- `[the owner asks, answer at once with "tell":] ...`: you wait for 45 seconds, then the helper offers to go on without the answer
- `[nothing yet, go on with the command "wait"]`: after 110 minutes, because Claude Code stops a command after two hours

If you have been away for 10 minutes, the bot leaves the voice channel and posts the summary in the text channel. "Ring in 30 min" and "Ring in 2 hours" never ring outside your hours, but at their start on the next day.

The call goes on in a process of its own until the question is answered, `end` closes it, or a day has passed.

## Where your words go

- Your voice goes through Discord, encrypted from end to end. Listening and speaking happen on your computer. What you say is never written to the disk, only its text.
- The text of the talk and the briefing go to Claude, like anything you write to your agent.
- Pings, summaries, written answers and decisions stay in your Discord channel.
- The log of the last call, with everything that was said, is `call-me-voice.log` in your folder for temporary files; `call` prints where. The next call overwrites it.

Speech recognition mishears, a loud noise can still sound like a "yeah", and the helper is a small model. Do not let a spoken yes alone delete, pay or publish anything.

## Tests

`cargo test` needs neither the models nor Discord. `cargo test -- --ignored` tries the models and the helper, which uses a little of your Claude plan.

## Contributing

Bug reports and small pull requests are welcome. For anything bigger, please open an issue first: the program should stay small.

## Known problem

songbird, the voice library, sometimes hears nothing after it joins an encrypted call ([issue 310](https://github.com/serenity-rs/songbird/issues/310)). If nothing is heard for 20 seconds, the bot joins again, up to three times.

## License

The source code is under the [MIT license](LICENSE). A built program also contains [espeak-ng](https://github.com/espeak-ng/espeak-ng), which is under the GPL, version 3 or later. If you pass on a built program, the GPL applies to it as a whole. That is why there are no downloads here.

The models are not part of this repository. Kokoro is under Apache 2.0, Silero is under MIT, and Parakeet by NVIDIA is under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
