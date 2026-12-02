# Pigeon for iOS

Pigeon for iOS opens on Timeline. The floating bar opens Timeline, Activity, Search or Settings.
Timeline shows pinned work and a filterable history. Activity has its own range and shows which
sources did not answer. Settings lists the spaces and their areas from `console_manifest`.

The app signs in with OAuth and PKCE. Reads go through `/app/op`. A card can be checked without
applying it. To approve, review the changes and digest, then use a passkey. A secret is entered
again for approval; the app doesn't store it. Timeline's one-click actions keep their own passkey
confirmation. See [the iOS timeline plan](../docs/plans/ios-timeline-app.md).

## Not built on Linux

This code cannot be compiled on Linux. It is outside the Rust gate: `sh ci/runner/test.sh` never
compiles Swift. Use the macOS `ios-check` job for an unsigned build and the simulator suite.

## Tests

`PigeonTests` covers capability options: the
answers of `capability_options` and `capabilities_options` decoded from the console's recorded
fixtures (read from `src/capabilities/src/console/web/fixtures/`, so they cannot drift), and the
record edits the Manage screen makes (`OptionsEdit`), and the timeline's reads (`TimelineTests`:
`timeline_list`, `timeline_summary`, `capability_areas` and `app_area_plan`, from the same
fixtures and from small made-up answers). `ci/check.sh` compiles them and runs them
when the agent has an iPhone simulator. Run it with Product › Test in
Xcode, or `xcodebuild test -project Pigeon.xcodeproj -scheme Pigeon -destination 'platform=iOS
Simulator,name=iPhone 17'` after `xcodegen generate`.

## Build on a Mac

Xcode 26.6 (see `.xcode-version`) and XcodeGen are needed.

```sh
brew install xcodegen
cd ios && xcodegen generate && open Pigeon.xcodeproj
```

Or, for an unsigned simulator build: `sh ci/check.sh`. Set your own development team in Xcode to
run on a device. No team id is kept in this repository.

## Push notifications

When signed in, the app asks once to allow notifications. If the person allows them, it
registers with APNs and sends the device token to the platform (`apns_register`, app
`pigeon`). The environment is read from the embedded provisioning profile (`aps-environment`);
without one, Debug builds use `development` and Release builds use `production`. The release
script sets the entitlement to `production` for TestFlight and the App Store. Signing out
calls `apns_unregister` first, and a failure does not block it.

## Sign-in is not complete yet

Sign-in on a device needs the platform to serve `/.well-known/apple-app-site-association` for the
app's team and bundle id (`dev.pigeon.app`, which takes over the old app's App Store Connect
record). That is not built yet (see docs/plans/ios.md).
Until then, sign-in cannot complete on a device.
