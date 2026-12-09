# Microsoft Teams

Connect a single-tenant Teams bot in Microsoft's public cloud using the
Microsoft 365 Agents SDK. You need a tenant that permits installing your Teams
app, an Azure Bot registration, and a public HTTPS endpoint. A tenant administrator
may need to approve custom app upload or installation.

## Get the first reply

1. Create a **single-tenant** Microsoft Entra application and a client secret.
   Record its **Application (client) ID**, **Directory (tenant) ID**, and the
   secret **value** (not the secret ID). Create an Azure Bot resource using this
   app ID and tenant; enable its **Microsoft Teams** channel. Microsoft's
   [Agents SDK quickstart](https://learn.microsoft.com/en-us/microsoft-365/agents-sdk/quickstart)
   describes the registration options.
2. From this repository, install and start the echo server:

   ```bash
   python -m pip install -e '.[teams]'
   export TEAMS_APP_ID='application-client-id'
   export TEAMS_TENANT_ID='directory-tenant-id'
   export TEAMS_APP_PASSWORD='client-secret-value'
   python examples/teams_echo.py
   ```

   It listens on `127.0.0.1:3978`. Forward a public HTTPS URL through a development
   tunnel to this port, or deploy behind an HTTPS reverse proxy. For containers,
   set `TEAMS_HOST=0.0.0.0`; `TEAMS_PORT` overrides the port.
3. Set the Azure Bot **Messaging endpoint** to
   `https://YOUR_HOST/api/messages`. Keep bearer authorization enabled. Anonymous
   curl requests are expected to return 401; they do not test a Teams conversation.
4. In the [Teams Developer Portal](https://dev.teams.microsoft.com/), create a
   Teams app and add a bot capability using the same app ID. Enable **Personal**
   scope first; optionally add **Team** and **Group Chat** scopes. Complete the
   portal's required app metadata/icons, download the app package, and upload it
   through Teams **Apps → Manage your apps → Upload an app** (subject to tenant
   policy). Install it for yourself or in your test team.
5. Send `hello` in the bot's personal chat. Expect `hello` back. In a team/channel
   or group chat, send `@YourBot hello`. Stop the local server with Ctrl+C.

## Routing and hosting

Personal chats accept ordinary messages. Group chats and channels require a bot
mention on each incoming message. Personal and group chats retain their shared
conversation; channel replies preserve the original root thread. Only the bot's
own mention is removed. Sender IDs remain Teams IDs scoped by the configured
tenant; display names do not authorize access.

`Teams(app_id=..., app_password=..., tenant_id=...)` validates Microsoft JWTs,
audience/issuer, the configured tenant, and HTTPS Microsoft service URLs. This
adapter supports public-cloud single-tenant client-secret authentication. It does
not add Graph chat-reading permissions, tenant-wide message subscriptions,
anonymous emulator access, or sovereign-cloud configuration.

For an existing aiohttp host, use `teams.create_app()` and manage its runner
yourself. This keeps the authentication middleware and `/api/messages` route.
Bind a receiver before serving requests and call `await teams.close()` at
shutdown. Use either your host or `teams.run()`, not both. Supplying `adapter=`
injects a Microsoft `CloudAdapter` for tests or a host-owned connector factory;
the adapter's turn-error handler is replaced so errors propagate rather than
posting diagnostics to the conversation.

A host with its own HTTP server and durable inbox calls
`await teams.accept(authorization_header, activity)` from its route. It applies
the same token, tenant and service URL checks and returns the normalized
`Message`, or `None` for an activity that is not an addressed message.
`PermissionError` means respond 401 and `ValueError` 400. Save the message
before acknowledging: Teams can redeliver, so use `Message.id` as the duplicate
key. Any later `Teams` instance for the same app can `reply()` to the saved
message. `metadata["sender_object_id"]` with `metadata["tenant_id"]` identifies
the Microsoft Entra user.

A message is accepted only with the Bot Connector's own token: its issuer is
`https://api.botframework.com` and its `serviceurl` claim equals the activity's
`serviceUrl`, as Microsoft
[requires](https://learn.microsoft.com/en-us/azure/bot-service/rest-api/bot-framework-rest-connector-authentication#step-4-verify-the-jwt-token).
A token your own tenant issued for the app is refused, on `accept()` and on the
built-in route, because any application in the tenant can obtain one and it says
nothing about who sent the activity.

Normal messages are acknowledged with HTTP 202 after admission to bounded
background work; replies use a fresh continuation context, not an expired HTTP
turn. A full queue returns 503 before admission. See [delivery semantics](providers.md#delivery-and-shutdown).

Replies are sent as Teams
[extended Markdown](https://learn.microsoft.com/en-us/microsoftteams/platform/bots/how-to/format-your-bot-messages),
so Markdown from a model renders with tables, fenced code and task lists. HTML is
not rendered. A reply accepts up to 24,000 UTF-8 bytes, leaving room for the
activity envelope below Teams' message limit. Split larger answers into separate
replies. When Microsoft refuses a reply, or cannot be reached, `reply()` raises
`TeamsError` with `status` and `retry_after`: send the same reply again after
that many seconds, or not at all when it is `None`. Microsoft's 412, 429, 502
and 504 are retried, honoring `Retry-After` between 1 second and 1 hour. Any
other exception leaves the outcome unknown. Incoming file/card metadata is
retained, but download, upload, cards, card actions, and native-history
capabilities are not implemented here.

## Troubleshooting and maintenance

| Symptom | Check |
| --- | --- |
| HTTP 401 from real Teams traffic | Azure Bot app ID, tenant, client-secret value/expiry, and proxy forwarding of `Authorization`. |
| Bot not available in Teams | Teams channel enabled in Azure Bot; matching manifest bot ID; tenant custom-app policy. |
| DM works but channel does not | Install the app in that team and mention it on each message. |
| No traffic at `/api/messages` | Public HTTPS endpoint and tunnel/proxy path point to this process. |
| Send fails after setup worked | Rotate an expired client secret and restart; verify the app remains installed. |

Local tests use Microsoft's real activity, continuation, and routing code with
fake connectors, plus unauthenticated-request rejection. They do not validate
your Azure registration. The first live Teams reply above verifies that setup.
