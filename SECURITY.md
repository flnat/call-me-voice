# Security

Please report a problem in private: on GitHub under "Security", "Report a vulnerability".

What the program trusts:

- **The owner of the Discord server.** Whoever owns the one server that the bot is in can answer. So the bot must not be public, see the setup in the [README](README.md).
- **Everything that runs as your user on the Mac.** It can use the commands and read the log of the last call.
- **The agent's briefing.** The helper has no tools, so a bad briefing can mislead it, but cannot make it do anything besides talking.

The bot's token stays in the keychain. If it gets out, reset it on the bot's page at Discord.
