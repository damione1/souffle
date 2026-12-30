// Pauses what plays, waits, and gives it back. One process per pause.
//
// Orders come on stdin, one per line: `pause`, then `resume` or `leave`. The
// end of stdin means the app is gone, and counts as `resume` once something is
// paused. The only thing written is the pid of the player, before any pause, so
// a closed pipe can never end this process while it holds one.

ObjC.import('Foundation');
ObjC.bindFunction('alarm', ['unsigned int', ['unsigned int']]);

const PLAY = 0;
const PAUSE = 1;
// Players publish their position up to 300 ms after they pause (measured).
const POSITION_DELAY = 1;
const POSITION_MARGIN = 1;

// Apple closed this framework to other apps in macOS 15.4, but not to its own
// programs, osascript included. Anything missing throws, which sends nothing.
function mediaRemote() {
    $.NSBundle.bundleWithPath('/System/Library/PrivateFrameworks/MediaRemote.framework').load;
    ObjC.bindFunction('MRMediaRemoteSendCommand', ['bool', ['int', 'id']]);
    const request = $.NSClassFromString('MRNowPlayingRequest');
    const pid = () => Number(request.localNowPlayingPlayerPath.client.processIdentifier);
    return {
        pid,
        read() {
            const info = request.localNowPlayingItem.nowPlayingInfo;
            const field = (name) => {
                const value = info.objectForKey('kMRMediaRemoteNowPlayingInfo' + name);
                return value.isNil() ? null : ObjC.unwrap(value.description) || null;
            };
            const elapsed = field('ElapsedTime');
            return {
                playing: Boolean(request.localIsPlaying),
                pid: pid(),
                title: field('Title'),
                // Not `ContentItemIdentifier`: most players get a new one each
                // time they publish, a pause included (measured).
                identifier: field('UniqueIdentifier'),
                elapsed: elapsed === null ? null : Number(elapsed),
            };
        },
        send(command) {
            return Boolean($.MRMediaRemoteSendCommand(command, $()));
        },
    };
}

let received = '';

function nextOrder() {
    while (!received.includes('\n')) {
        const data = $.NSFileHandle.fileHandleWithStandardInput.availableData;
        if (Number(data.length) === 0) return null;
        received += ObjC.unwrap($.NSString.alloc.initWithDataEncoding(data, $.NSUTF8StringEncoding));
    }
    const end = received.indexOf('\n');
    const order = received.slice(0, end);
    received = received.slice(end + 1);
    return order;
}

function tellPlayer(pid) {
    const line = $(pid + '\n').dataUsingEncoding($.NSUTF8StringEncoding);
    $.NSFileHandle.fileHandleWithStandardOutput.writeData(line);
}

// Without a title or an identifier, nothing tells this item from the next.
function isKnown(item) {
    return item.pid > 0 && (item.title !== null || item.identifier !== null);
}

function isSame(item, now) {
    return now.pid === item.pid && now.title === item.title && now.identifier === item.identifier;
}

function isAtSamePosition(held, now) {
    if (Number.isFinite(held.elapsed) && Number.isFinite(now.elapsed)) {
        return Math.abs(now.elapsed - held.elapsed) <= POSITION_MARGIN;
    }
    // A live stream has no position.
    return held.elapsed === null && now.elapsed === null
        && now.title !== null && now.identifier !== null;
}

// The command goes to whoever is the player by then.
function send(media, item, command) {
    return media.pid() === item.pid && media.send(command);
}

function becomes(media, item, playing) {
    for (let tries = 0; tries < 40; tries++) {
        const now = media.read();
        if (!isSame(item, now)) return false;
        if (now.playing === playing) return true;
        delay(0.05);
    }
    return false;
}

// `limit`: seconds between two waits for the app. Past it the system ends the
// process, so a call that hangs cannot outlive the app.
function hold(connect, limit) {
    $.alarm(limit);
    const media = connect();
    const item = media.read();
    if (!item.playing || !isKnown(item)) return;
    tellPlayer(item.pid);

    $.alarm(0);
    if (nextOrder() !== 'pause') return;

    $.alarm(limit);
    const target = media.read();
    if (!target.playing || !isSame(item, target)) return;
    if (!send(media, item, PAUSE)) return;
    if (!becomes(media, item, false)) return;
    delay(POSITION_DELAY);
    const held = media.read();
    if (held.playing || !isSame(item, held)) return;

    $.alarm(0);
    if (nextOrder() === 'leave') return;

    $.alarm(limit);
    const now = media.read();
    if (now.playing || !isSame(item, now) || !isAtSamePosition(held, now)) return;
    if (!send(media, item, PLAY)) return;
    // The next dictation reads this state.
    becomes(media, item, true);
}

function run() {
    hold(mediaRemote, 5);
}
