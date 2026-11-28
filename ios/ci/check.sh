#!/usr/bin/env bash
# Builds the iOS app and its tests for the simulator, unsigned, and runs the tests on a
# simulator when the agent has one. Runs on a macOS agent only, with the Xcode of
# ios/.xcode-version (docs/plans/ios.md). The Rust gate never runs it.
set -euo pipefail
cd "$(dirname "$0")/.."
. ci/xcodegen.sh
trap 'rm -rf "$tools"' EXIT

echo "Xcode: $(xcodebuild -version | head -1); XcodeGen: $("$xcodegen" --version)"
"$xcodegen" generate
log="$tools/build.log"

# On a failure, the compiler's errors again at the end, where the job's log tail shows them.
errors() {
  echo "--- errors ---"
  grep -E "(error|fatal error):|\*\* .* FAILED \*\*|Testing failed|XCTAssert|failed \(" "$log" | head -80 || true
}

# The app and its tests (PigeonTests), compiled for the simulator, unsigned.
if ! xcodebuild build-for-testing \
  -project Pigeon.xcodeproj \
  -scheme Pigeon \
  -destination 'generic/platform=iOS Simulator' \
  -derivedDataPath build \
  CODE_SIGNING_ALLOWED=NO >"$log" 2>&1; then
  tail -40 "$log"
  errors
  exit 1
fi
echo "** BUILD FOR TESTING SUCCEEDED **"

# The tests, on the first available iPhone simulator; skipped when the agent has none.
sim=$(xcrun simctl list devices available | grep -E '^ +iPhone' | head -1 | grep -oE '[0-9A-F-]{36}' || true)
if [ -z "$sim" ]; then
  echo "No iPhone simulator on this agent: tests compiled, not run."
  exit 0
fi
if ! xcodebuild test-without-building \
  -project Pigeon.xcodeproj \
  -scheme Pigeon \
  -destination "id=$sim" \
  -derivedDataPath build \
  CODE_SIGNING_ALLOWED=NO >"$log" 2>&1; then
  tail -40 "$log"
  errors
  exit 1
fi
grep -E "Executed [0-9]+ tests?" "$log" | tail -1 || true
echo "** TESTS SUCCEEDED **"
