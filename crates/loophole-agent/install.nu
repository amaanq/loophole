# Builds loophole-agent in a macOS guest and runs it there as a LaunchAgent. The guest needs
# Rust, passwordless sudo for the ssh user, and SIP off so the TCC grants can be written.
def main [target: string] {
    let repo = $env.FILE_PWD | path join ../.. | path expand
    let bin = '/usr/local/bin/loophole-agent'
    let plist = '~/Library/LaunchAgents/dev.loophole.agent.plist'
    let tcc = '/Library/Application Support/com.apple.TCC/TCC.db'
    # macOS asks again every month unless the next reminder is pushed out.
    let approvals = '~/Library/Group\ Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist'
    let entry = $":($bin)"

    ^rsync -a --delete --exclude target --exclude .jj --exclude .git $"($repo)/" $"($target):loophole/"
    ^ssh $target 'cd loophole && cargo build --release -p loophole-agent'
    ^scp $"($repo)/crates/loophole-agent/dev.loophole.agent.plist" $"($target):($plist)"

    let grants = [kTCCServiceScreenCapture kTCCServiceAccessibility kTCCServicePostEvent]
        | each {|s| $"insert or replace into access \(service, client, client_type, auth_value, auth_reason, auth_version, indirect_object_identifier, flags, boot_uuid) values \('($s)', '($bin)', 1, 2, 4, 1, 'UNUSED', 0, 'UNUSED');" }
        | str join ' '

    ^ssh $target $"
        launchctl bootout gui/$\(id -u)/dev.loophole.agent 2>/dev/null
        sudo install -m 755 loophole/target/release/loophole-agent ($bin) &&
        sudo sqlite3 '($tcc)' \"($grants)\" &&
        sudo killall tccd 2>/dev/null
        /usr/libexec/PlistBuddy -c 'Add ($entry) dict' ($approvals) 2>/dev/null
        /usr/libexec/PlistBuddy -c 'Delete ($entry):kScreenCapturePrivacyHintDate' ($approvals) 2>/dev/null
        /usr/libexec/PlistBuddy -c 'Add ($entry):kScreenCapturePrivacyHintDate date \"Fri Jan 01 00:00:00 UTC 2100\"' ($approvals)
        launchctl bootstrap gui/$\(id -u) ($plist)
    "
}
