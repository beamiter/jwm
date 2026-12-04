-- Deterministic scheduling fixture for the REAL mpv core, not a playlist mock.
-- It loads the shipping ui.lua and calls its captured input/observer callbacks
-- in a specified order. Canvas and pointer coordinates are synthetic; native
-- X11 event delivery is covered separately by test_player_queue_identity.py.
local real = require 'mp'
local utils = require 'mp.utils'
local msg = require 'mp.msg'
local source = assert(os.getenv('JWM_QUEUE_UI_SOURCE'))
local output = assert(os.getenv('JWM_QUEUE_EVIDENCE'))
local scenario = assert(os.getenv('JWM_QUEUE_CASE'))
local media = assert(os.getenv('JWM_QUEUE_MEDIA'))
local sections, bindings, messages, observers = {}, {}, {}, {}
local pointer_x, pointer_y, drawn_overlay = -1, -1, nil
local hold_observers, started, finished = true, false, false
local report = {case=scenario, mode='real-mpv-core/deterministic-callback-order',
    ui_source=source, mpv_version=real.get_property('mpv-version'),
    snapshots={}, events={}, position_writes={}}
local expected_playing_id, expected_start_file_id, keep_playing_id, observe_until
local mutate_after_read
local mutate_after_selection, selection_target
local mutate_after_current_clear

local function after_selection()
    if not mutate_after_selection then return end
    local selected
    for _, row in ipairs(real.get_property_native('playlist', {})) do
        if row.current then selected=row.id end
    end
    if selected ~= selection_target then return end
    local mutate = mutate_after_selection
    mutate_after_selection = nil
    report.resume_injection_fired = true
    mutate()
end

local function snapshot(label)
    local list = real.get_property_native('playlist', {})
    local state = {label=label, playlist=list,
        position=real.get_property_number('playlist-pos', -1),
        playing_position=real.get_property_number('playlist-playing-pos', -1),
        pause=real.get_property_native('pause'),
        idle=real.get_property_native('idle-active')}
    for _, row in ipairs(list) do
        if row.current then state.current_id=row.id end
        if row.playing then state.playing_id=row.id end
    end
    report.snapshots[#report.snapshots+1] = state
    return state
end

local function after_current_clear()
    if not mutate_after_current_clear then return end
    for _, row in ipairs(real.get_property_native('playlist', {})) do
        if row.current then return end
    end
    local mutate = mutate_after_current_clear
    mutate_after_current_clear = nil
    report.current_clear_injection_fired = true
    snapshot('current-cleared-before-mutation')
    mutate()
    snapshot('current-cleared-after-mutation')
end

local function finish(ok, err)
    real.msg.info('queue fixture: finish requested, success='..tostring(ok))
    if finished then return end
    finished = true
    report.success, report.error = ok, err
    snapshot('final')
    local encoded, encode_error = utils.format_json(report)
    if not encoded then
        msg.error('Could not encode queue evidence: '..tostring(encode_error))
        real.commandv('quit', 1)
        return
    end
    local file = assert(io.open(output..'.tmp', 'w'))
    file:write(encoded)
    file:close()
    assert(os.rename(output..'.tmp', output))
    if not ok then msg.error(tostring(err)) end
    real.commandv('quit', ok and 0 or 1)
end

real.register_event('start-file', function(event)
    report.events[#report.events+1] = {event='start-file', id=event.playlist_entry_id}
end)
real.register_event('end-file', function(event)
    report.events[#report.events+1] = {event='end-file', id=event.playlist_entry_id,
        reason=event.reason}
end)

local proxy = setmetatable({}, {__index=real})
proxy.get_property_native = function(name, default)
    local value, err = real.get_property_native(name, default)
    if name == 'playlist' and mutate_after_read then
        -- Keep mpv's real snapshot, mutate the real core, then let the UI
        -- finish resolving the old snapshot. No fake IDs or setter results.
        local mutate = mutate_after_read
        mutate_after_read = nil
        report.lookup_injection_fired = true
        snapshot('lookup-snapshot-before-mutation')
        mutate()
        snapshot('lookup-snapshot-after-mutation')
    end
    return value, err
end
proxy.get_osd_size = function() return 960, 600 end
proxy.get_mouse_pos = function() return pointer_x, pointer_y end
proxy.create_osd_overlay = function(kind)
    local overlay = real.create_osd_overlay(kind)
    drawn_overlay = overlay
    return overlay
end
proxy.set_key_bindings = function(values, section, flags)
    sections[section] = {}
    for _, value in ipairs(values) do sections[section][value[1]] = value end
    return real.set_key_bindings(values, section, flags)
end
proxy.add_key_binding = function(key, name, callback, flags)
    bindings[key] = callback
    return real.add_key_binding(key, name, callback, flags)
end
proxy.register_script_message = function(name, callback)
    messages[name] = callback
    return real.register_script_message(name, callback)
end
proxy.observe_property = function(name, kind, callback)
    observers[name] = callback
    return real.observe_property(name, kind, function(...)
        if not hold_observers then callback(...) end
    end)
end
proxy.set_property_number = function(name, value)
    if name == 'playlist-pos' then
        report.position_writes[#report.position_writes+1] = value
    end
    local ok, err = real.set_property_number(name, value)
    if name == 'playlist-pos' then after_selection() end
    return ok, err
end
proxy.commandv = function(...)
    local ok, err = real.commandv(...)
    after_current_clear()
    after_selection()
    return ok, err
end
real.msg.info('queue fixture: loading shipping script for '..scenario)
package.loaded.mp = proxy
local loaded, load_error = xpcall(function() dofile(source) end, debug.traceback)
package.loaded.mp = real
if not loaded then finish(false, tostring(load_error)); return end
real.msg.info('queue fixture: shipping script loaded')

local function command(...)
    local ok, err = real.commandv(...)
    assert(ok, tostring(err))
end
local function key(name)
    assert(sections['jwm-panel-keys'][name], 'missing key '..name)[2]()
end
local function redraw()
    observers.playlist('playlist', real.get_property_native('playlist', {}))
end
local function point_at_second_row()
    pointer_x, pointer_y = 700, 160
    bindings.mouse_move()
end
local function click_stale_row()
    sections['jwm-panel-mouse'].MBTN_LEFT[3]()
end
local function rows() return real.get_property_native('playlist', {}) end
local function index_of(id)
    for i, row in ipairs(rows()) do if row.id == id then return i-1 end end
    error('missing playlist ID '..tostring(id))
end
local function unchanged(label, id)
    local state = snapshot(label)
    assert(state.current_id == id, label..': wrong current ID')
    assert(state.pause == true, label..': input unexpectedly unpaused playback')
end
local function activated(label, id)
    local state = snapshot(label)
    assert(state.current_id == id, label..': wrong activated ID')
    assert(state.pause == false, label..': successful activation must unpause')
    expected_playing_id = id
    expected_start_file_id = id
end
local function replace(id)
    local old = rows()[index_of(id)+1]
    local position = index_of(id)
    command('playlist-remove', position)
    command('loadfile', media, 'append')
    local list = rows()
    local replacement = list[#list]
    assert(replacement.id ~= id, 'mpv reused a removed playlist ID')
    assert(replacement.filename == old.filename, 'replacement filename differs')
    command('playlist-move', #list-1, position)
    assert(rows()[position+1].id == replacement.id, 'replacement is not at the old position')
    snapshot('same-name-replacement')
    return replacement.id
end
local function clear()
    -- playlist-clear preserves the playing entry. stop without keep-playlist
    -- is the actual empty-queue operation and must leave no rows at all.
    command('stop')
    assert(#rows() == 0, 'stop did not empty the real playlist')
    snapshot('cleared')
end

local function run()
    assert(real.get_property_native('pause') == true, 'fixture must start paused')
    while #rows() < 12 do command('loadfile', media, 'append') end
    local initial = rows()
    local original, target = initial[1].id, initial[2].id
    assert(original ~= target and initial[1].filename == initial[2].filename)
    report.original_id, report.target_id = original, target
    if scenario == 'current-is-not-playing' or scenario == 'current-clear-restore' or scenario == 'current-clear-move' then
        assert(real.set_property_number('playlist-current-pos', 1))
        local state = snapshot('current-differs-from-decoder')
        assert(state.current_id == target and state.playing_id == original,
            'fixture must distinguish current and playing IDs')
    elseif scenario == 'no-current-lookup-miss' then
        assert(real.set_property_number('playlist-current-pos', -1))
        local state = snapshot('playing-without-current')
        assert(state.current_id == nil and state.playing_id == original)
    end
    messages['jwm-queue']()
    key('HOME'); key('DOWN')
    snapshot('selected-second-occurrence')

    if scenario == 'current-is-not-playing' then
        key('ENTER')
        activated('enter-current-but-not-playing', target)
    elseif scenario == 'current-clear-restore' or scenario == 'current-clear-move' then
        point_at_second_row()
        mutate_after_current_clear = function()
            if scenario == 'current-clear-restore' then
                assert(real.set_property_number('playlist-current-pos', index_of(target)))
            else
                command('playlist-move', index_of(target), 12)
            end
        end
        click_stale_row()
        assert(report.current_clear_injection_fired, 'clear-current/select interleaving did not execute')
        local expected_current
        if scenario == 'current-clear-restore' then expected_current=target end
        unchanged('clear-current-race-rejected', expected_current)
        expected_playing_id, keep_playing_id, observe_until = original, original, real.get_time()+.15
    elseif scenario == 'no-current-lookup-miss' then
        point_at_second_row()
        mutate_after_read = function()
            command('playlist-move', index_of(target), 12)
        end
        click_stale_row()
        assert(report.lookup_injection_fired, 'no-current lookup interleaving did not execute')
        unchanged('lookup-miss-preserves-no-current', nil)
        expected_playing_id, keep_playing_id, observe_until = original, original, real.get_time()+.15
    elseif scenario == 'playlist-clear-preserves-playing' then
        point_at_second_row()
        command('playlist-clear')
        local remaining = rows()
        assert(#remaining == 1 and remaining[1].id == original and remaining[1].playing,
            'playlist-clear must retain the actual playing entry')
        click_stale_row()
        unchanged('playlist-clear-stale-click-rejected', original)
        command('loadfile', media, 'append')
        redraw()
        key('HOME'); key('DOWN')
        command('playlist-clear')
        key('ENTER')
        unchanged('playlist-clear-stale-enter-rejected', original)
        remaining = rows()
        assert(#remaining == 1 and remaining[1].id == original and remaining[1].playing)
        expected_playing_id, keep_playing_id, observe_until = original, original, real.get_time()+.15
    elseif scenario == 'reorder-enter-observer-last' or scenario == 'reorder-enter-observer-first' then
        for _, destination in ipairs({11, 3, 10, 2, 12}) do
            command('playlist-move', index_of(target), destination)
            unchanged('reordered-'..destination, original)
            if scenario == 'reorder-enter-observer-first' then redraw() end
        end
        key('ENTER')
        activated('enter-after-five-reorders', target)
    elseif scenario == 'stale-mouse-moved' then
        point_at_second_row()
        command('playlist-move', index_of(target), 12)
        unchanged('moved-without-observer', original)
        click_stale_row()
        activated('stale-click-resolved-id', target)
    elseif scenario == 'lookup-reorder' or scenario == 'lookup-replace' or scenario == 'lookup-clear' then
        point_at_second_row()
        local replacement
        mutate_after_read = function()
            if scenario == 'lookup-reorder' then
                command('playlist-move', index_of(target), 12)
            elseif scenario == 'lookup-replace' then
                replacement = replace(target)
            else
                clear()
            end
        end
        click_stale_row()
        assert(report.lookup_injection_fired, 'lookup/write interleaving did not execute')
        local unchanged_id = original
        if scenario == 'lookup-clear' then unchanged_id=nil end
        unchanged('lookup-race-rejected', unchanged_id)
        if scenario ~= 'lookup-clear' then
            key('ENTER')
            activated('deliberate-enter-after-lookup-race', replacement or target)
        else
            assert(#rows() == 0, 'racing click recreated an entry')
        end
    elseif scenario == 'resume-reorder' or scenario == 'resume-replace' or scenario == 'resume-current-change' or scenario == 'resume-clear' then
        point_at_second_row()
        local changed
        selection_target = target
        mutate_after_selection = function()
            snapshot('selection-before-resume-mutation')
            if scenario == 'resume-reorder' then
                command('playlist-move', index_of(target), 12)
            elseif scenario == 'resume-replace' then
                replace(target)
            elseif scenario == 'resume-current-change' then
                assert(real.set_property_number('playlist-current-pos', index_of(original)))
            else
                clear()
            end
            changed = snapshot('selection-after-resume-mutation')
        end
        click_stale_row()
        assert(report.resume_injection_fired, 'selection/resume interleaving did not execute')
        unchanged('resume-rejects-changed-selection', changed.current_id)
    elseif scenario == 'stale-mouse-removed' then
        point_at_second_row()
        local replacement = replace(target)
        click_stale_row()
        unchanged('removed-stale-click-rejected', original)
        key('ENTER')
        activated('deliberate-enter-after-redraw', replacement)
    elseif scenario == 'removed-enter-before-observer' then
        local replacement = replace(target)
        key('ENTER')
        unchanged('first-enter-rejects-unseen-replacement', original)
        key('ENTER')
        activated('second-enter-accepts-shown-replacement', replacement)
    elseif scenario == 'removed-enter-after-observer' then
        local replacement = replace(target)
        redraw()
        unchanged('observer-does-not-start-replacement', original)
        key('ENTER')
        activated('enter-accepts-shown-replacement', replacement)
    elseif scenario == 'clear-stale-mouse' then
        point_at_second_row()
        clear()
        click_stale_row()
        unchanged('cleared-stale-click-rejected', nil)
        assert(#rows() == 0, 'stale click recreated an entry')
    elseif scenario == 'clear-before-enter' then
        clear()
        key('ENTER')
        unchanged('cleared-enter-rejected', nil)
        assert(#rows() == 0, 'Enter recreated an entry')
    elseif scenario == 'empty-append-before-observer' then
        clear()
        redraw()
        assert(drawn_overlay.data:find('Your queue is empty', 1, true), 'empty Queue was not drawn')
        command('loadfile', media, 'append')
        local replacement = rows()[1].id
        assert(replacement ~= target and replacement ~= original)
        unchanged('appended-without-observer', nil)
        key('ENTER')
        unchanged('first-enter-rejects-unseen-first-row', nil)
        key('ENTER')
        activated('second-enter-accepts-shown-first-row', replacement)
    else
        error('unknown scenario '..scenario)
    end
end

real.register_event('file-loaded', function()
    if started then return end
    started = true
    real.msg.info('queue fixture: received file-loaded')
    local ok, err = xpcall(run, debug.traceback)
    if not ok then finish(false, err); return end
    real.msg.info('queue fixture: scenario returned; observing decoder')
    local deadline = real.get_time()+4
    local function await_playing()
        if finished then return end
        local actual
        for _, row in ipairs(rows()) do if row.playing then actual=row.id end end
        local saw_start = expected_start_file_id == nil
        for _, event in ipairs(report.events) do
            if event.event == 'start-file' and event.id == expected_start_file_id then saw_start=true end
        end
        if keep_playing_id and actual ~= keep_playing_id then
            finish(false, 'safe refusal stopped or replaced the playing entry')
        elseif (expected_playing_id == nil or actual == expected_playing_id)
            and saw_start and (not observe_until or real.get_time() >= observe_until) then
            report.expected_playing_id = expected_playing_id
            report.expected_start_file_id = expected_start_file_id
            finish(true)
        elseif real.get_time() > deadline then
            finish(false, 'decoder did not start the intended ID: '..tostring(expected_playing_id))
        else
            real.add_timeout(.02, await_playing)
        end
    end
    real.add_timeout(.02, await_playing)
end)
real.add_timeout(10, function() finish(false, 'fixture timed out') end)
