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
    return {
        read() {
            const info = request.localNowPlayingItem.nowPlayingInfo;
            const field = (name) => {
                const value = info.objectForKey('kMRMediaRemoteNowPlayingInfo' + name);
                return value.isNil() ? null : ObjC.unwrap(value.description);
            };
            const elapsed = field('ElapsedTime');
            return {
                playing: Boolean(request.localIsPlaying),
                pid: Number(request.localNowPlayingPlayerPath.client.processIdentifier),
                title: field('Title'),
                elapsed: elapsed === null ? null : Number(elapsed),
            };
        },
        send(command) {
            $.MRMediaRemoteSendCommand(command, $());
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

function becomes(media, playing) {
    for (let tries = 0; tries < 40; tries++) {
        if (media.read().playing === playing) return true;
        delay(0.05);
    }
    return false;
}

function untouched(held, now) {
    const moved = held.elapsed === null || now.elapsed === null
        ? held.elapsed !== now.elapsed
        : Math.abs(now.elapsed - held.elapsed) > POSITION_MARGIN;
    return !now.playing && now.pid === held.pid && now.title === held.title && !moved;
}

// `limit`: seconds between two waits for the app. Past it the system ends the
// process, so a call that hangs cannot outlive the app.
function hold(media, limit) {
    $.alarm(limit);
    const player = media.read();
    if (!player.playing) return;
    tellPlayer(player.pid);

    $.alarm(0);
    if (nextOrder() !== 'pause') return;

    $.alarm(limit);
    const target = media.read();
    if (!target.playing || target.pid !== player.pid) return;
    media.send(PAUSE);
    if (!becomes(media, false)) return;
    delay(POSITION_DELAY);
    const held = media.read();
    if (held.playing || held.pid !== player.pid) return;

    $.alarm(0);
    if (nextOrder() === 'leave') return;

    $.alarm(limit);
    if (!untouched(held, media.read())) return;
    media.send(PLAY);
    // The next dictation reads this state.
    becomes(media, true);
}

function run() {
    hold(mediaRemote(), 5);
}
