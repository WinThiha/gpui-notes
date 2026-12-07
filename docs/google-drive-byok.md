# Google Drive Sync (BYOK)

`gpui-notes` supports syncing notes to Google Drive using your own Google Cloud OAuth credentials (**Bring Your Own Key / BYOK**). Because you use your own personal OAuth client, there is **zero shared quota** across users and you stay completely in control of API access.

> **Privacy & Scopes (`drive.file`, `userinfo.email`):** `gpui-notes` requests `https://www.googleapis.com/auth/drive.file` (for app-created folders and note files—never the rest of your Google Drive) and `https://www.googleapis.com/auth/userinfo.email` (to display the connected Google account email in Settings).

## 1. Create a Google Cloud Project & Enable the Drive API

1. Open the [Google Cloud Console](https://console.cloud.google.com/) and sign in with your Google account.
2. Create a new project (for example, `gpui-notes-sync`) and select it.
3. Go to **APIs & Services → Library**, search for **Google Drive API**, and click **Enable**.

## 2. Configure the OAuth Consent Screen

1. Go to **APIs & Services → OAuth consent screen** (or **Google Auth platform → Overview / Audience**).
2. Choose **External** as the User Type and click **Create**.
3. Fill in the required app name (e.g., `gpui-notes`) and your email address for User Support and Developer Contact, then save.
4. Under **Scopes**, add `.../auth/drive.file` if prompted (optional during setup since the app requests it at sign-in).
5. On the consent screen status / **Audience** page, click **Publish App** (leave it unverified; **do not** submit for Google verification).
   - **Why publish without verification?** Apps left in **Testing** mode expire refresh tokens every **7 days**, forcing you to re-authenticate weekly. Publishing an unverified personal project keeps refresh tokens long-lived; during sign-in you will simply click **Advanced → Go to `<your app>` (unsafe)** once for your own project.

## 3. Create a Desktop App OAuth Client ID

1. Go to **APIs & Services → Credentials** (or **Google Auth platform → Clients**).
2. Click **Create Credentials → OAuth client ID**.
3. Select **Desktop app** as the Application type and give it a name (e.g., `gpui-notes desktop`).
4. Click **Create**, then download the JSON file (`credentials.json` / `client_secret_....json`).

## 4. Import & Connect in `gpui-notes`

1. Open `gpui-notes` and press **Ctrl+,** (or click **Settings** in the sidebar), then open **Storage → Google Drive (BYOK)**.
2. Click **Import `credentials.json`** and select the file you downloaded.
3. Optionally customize:
   - **Drive folder name** (defaults to `gpui-notes`).
   - **Local mirror folder** (optional advanced setting; defaults to `%APPDATA%\Notes\drive-sync\<folder_name>`).
4. Click **Connect Google Drive**, complete the sign-in in your browser (accept the personal unverified-app prompt if shown), and grant access.

Your credentials and OAuth tokens are encrypted locally in `%APPDATA%\Notes\drive-credentials.dat`, and your synced Drive notes appear as a mounted folder alongside your local notes—including in `notes-mcp` when launched without `--root`.
