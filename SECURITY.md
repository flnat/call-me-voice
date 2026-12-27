# Security

Please report a problem in private: on GitHub under "Security", "Report a vulnerability".

What the program trusts:

- **The owner of the Discord server.** Whoever owns the one server that the bot is in can answer. So the bot must not be public, see the setup in the [README](README.md).
- **Everything that runs as your user on the computer.** It can use the commands and read the log of the last call. Other users of the same computer can see the briefing in the list of processes during a call.
- **The agent's briefing.** The helper has no tools, so a bad briefing can mislead it, but cannot make it do anything besides talking.

The bot's token stays in the Mac's keychain, or in the environment variable that you set. If it gets out, reset it on the bot's page at Discord.
