# Passkeys and security keys

Sign in to oak.space with a passkey, or with a hardware security key such as a YubiKey.

## Add a key

Open **Settings → Sign-in**, name the key and press **Add key**. Your browser asks for the key, and for its PIN or your fingerprint. An account can have 20.

Keys are tied to oak.space, and Oak keeps only their public half.

## Signing in with one

Press **Use a passkey** on the log-in page. There's nothing to type first.

Once an account has a key, signing in with its password asks for a key too. Signing in with GitHub doesn't ask for one.

`oak login` signs in through the browser, so keys work there. A login the CLI already has isn't affected, and neither are [API keys](api-keys.md).

Keep at least two, in different places. There are no recovery codes, and resetting the password doesn't remove the key step.

## Turning off the password

With two keys, **Turn off password sign-in** stops the password from working, resets included. It can also sign you out everywhere else, the CLI included. After that a key can be removed only while two other ways in remain, counting a linked GitHub account. You can turn the password back on from the same place.

## Confirming it's you

An account with keys is asked to confirm it's you before changing how it signs in, its email, its [signing keys](signing.md) or its GitHub link, or being deleted, unless it did so in the last 15 minutes.

## Other keys

| Key | For |
|---|---|
| Passkey or security key | Signing in to oak.space. This page. |
| [Signing key](signing.md) | An SSH key that signs your commits. |
| [Device key](encrypted-paths.md) | Opens encrypted paths on one machine. |
| [API key](api-keys.md) | A token for scripts and agents. |
