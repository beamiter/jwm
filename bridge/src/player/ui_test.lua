-- mpv --no-config --vo=null --ao=null --idle=yes --script=.../ui_test.lua
local real = require 'mp'
local utils = require 'mp.utils'
local bindings, messages, groups, observers, commands, pending, timers = {}, {}, {}, {}, {}, {}, {}
local defer_frame_step, one_shots = false, {}
local modern_theme_properties, legacy_theme_writes = true, 0
local queue_writes, reject_playlist_position, reject_playlist_current = {}, false, false
local playlist_snapshot_hook, playlist_snapshot_reads, after_queue_position, after_queue_current
local mouse_x, mouse_y, now, osd_w, osd_h = 0, 0, 0, 960, 600
local props = {playlist={}, ['track-list']={}, sid='no', hwdec='auto-safe', fullscreen=false,
    ['idle-active']=false, seekable=true, ['play-direction']='forward', shuffle=false,
    duration=120, ['time-pos']=30, volume=50, speed=1,
    ['keep-open']='no', ['keep-open-pause']='yes', ['loop-file']='no', ['ab-loop-count']='inf'}
for i=1,300 do props.playlist[i]={id=i,filename='/music/Track '..i..'.flac',current=i==1,playing=i==1} end
local overlay = {update=function() end,remove=function() end}
local function snapshot(value)
    if type(value)~='table' then return value end
    local copy={}
    for key,item in pairs(value) do copy[key]=snapshot(item) end
    return copy
end
local function set(name,value)
    if name=='playlist-pos' or name=='playlist-current-pos' or name=='pause' then
        queue_writes[#queue_writes+1]={name,value}
    end
    if name=='playlist-pos' and reject_playlist_position then return nil,'property unavailable' end
    if name=='playlist-current-pos' and reject_playlist_current then return nil,'property unavailable' end
    if name=='pause' or name=='shuffle' then value=value=='yes' or value==true end
    if name=='playlist-pos' or name=='playlist-current-pos' then
        value=tonumber(value)
        if not value then return nil,'invalid numeric value' end
        -- mpv's same-position setter does not switch a different playing file.
        local change_playing=name=='playlist-pos' and value~=props['playlist-pos']
        props['playlist-pos']=value
        for row,entry in ipairs(props.playlist) do
            entry.current=row==value+1
            if change_playing then entry.playing=row==value+1 end
        end
    end
    props[name]=value
    if observers[name] then observers[name]() end
    return true
end
local function core_queue_command(args)
    assert(#args==5 and args[1]=='no-osd' and args[2]=='expand-properties' and args[3]=='set','guarded activation uses argument arrays')
    local text=args[4]..' '..args[5]
    local position,id=text:match('=playlist/(%d+)/id==(%d+)')
    assert(position and id,'queue activation must use the core ID guard')
    -- Evaluate only the documented subset used by the guarded commands.
    -- Each command expands against one core snapshot, with no Lua observer
    -- callbacks or external mutations between expansion and its property set.
    local function condition(test)
        local row,property,expected=test:match('^=playlist/(%d+)/([%a%-]+)==(%w+)$')
        assert(row==position,'all queue conditions must guard the same index')
        assert(property=='id' or property=='current' or property=='playing','unexpected queue condition')
        local entry=props.playlist[tonumber(row)+1]
        if property=='id' then
            assert(expected==id,'all identity conditions must guard the same ID')
            return entry and entry.id==tonumber(expected) or false
        end
        assert(expected=='yes','current and playing guards compare raw yes, not property presence')
        return entry and entry[property]==true or false
    end
    local expand
    expand=function(value)
        local output={}
        local cursor=1
        while cursor<=#value do
            local first=value:find('${',cursor,true)
            if not first then output[#output+1]=value:sub(cursor); break end
            output[#output+1]=value:sub(cursor,first-1)
            local last,depth=first+2,1
            while depth>0 and last<=#value do
                if value:sub(last,last+1)=='${' then depth=depth+1; last=last+2
                elseif value:sub(last,last)=='}' then depth=depth-1; last=last+1
                else last=last+1 end
            end
            assert(depth==0,'balanced core property expansion')
            local expression=value:sub(first+2,last-2)
            if expression=='=pause' then output[#output+1]=props.pause and 'yes' or 'no'
            else
                local kind,test,payload=expression:match('^([?!])([^:]+):(.*)$')
                assert(kind and test and payload,'only conditional expressions and raw pause are allowed')
                local matches=condition(test)
                if kind=='!' then matches=not matches end
                if matches then output[#output+1]=expand(payload) end
            end
            cursor=last
        end
        return table.concat(output)
    end
    local property,value=expand(args[4]),expand(args[5])
    assert(property=='playlist-pos' or property=='playlist-current-pos' or property=='pause','guarded command writes only queue position/current or pause')
    commands[#commands+1]=args
    local result,err=set(property,value)
    if property=='playlist-current-pos' and after_queue_current then
        local hook=after_queue_current
        after_queue_current=nil
        hook()
    elseif property=='playlist-pos' and after_queue_position then
        local hook=after_queue_position
        after_queue_position=nil
        hook()
    end
    return result,err
end
local mock = {
    create_osd_overlay=function() return overlay end,
    get_time=function() return now end,
    get_osd_size=function() return osd_w,osd_h end,
    get_mouse_pos=function() return mouse_x,mouse_y end,
    get_property=function(name,default) local v=props[name]; if v==nil then return default end; return v end,
    -- mpv returns an independent native snapshot, not aliases into its queue.
    get_property_native=function(name,default)
        local value=props[name]
        if value==nil then return default,'unavailable' end
        local result=snapshot(value)
        if name=='playlist' and playlist_snapshot_hook then
            playlist_snapshot_reads=playlist_snapshot_reads-1
            if playlist_snapshot_reads==0 then
                local hook=playlist_snapshot_hook
                playlist_snapshot_hook=nil
                hook()
            end
        end
        return result
    end,
    set_property=set, set_property_number=set,
    set_property_native=function(name,value)
        assert(name=='user-data/jwm-player/theme-revision','use namespaced modern theme receipt')
        if not modern_theme_properties then return nil,'property not found' end
        return set(name,value)
    end,
    commandv=function(...)
        local args={...}
        if args[1]=='no-osd' then return core_queue_command(args) end
        commands[#commands+1]=args
        if args[1]=='cycle' then set(args[2],not props[args[2]]) end
        if args[1]=='seek' then set('time-pos',args[2]) end
        if args[1]=='frame-step' then
            assert(props['keep-open']=='always' and props['loop-file']=='no'
                and props['ab-loop-count']=='0','step cannot run unsheltered')
            set('pause',not defer_frame_step)
        end
        if args[1]=='playlist-move' then
            local from,to=args[2]+1,args[3]+1
            local entry=table.remove(props.playlist,from)
            table.insert(props.playlist,from<to and to-1 or to,entry)
        elseif args[1]=='playlist-shuffle' then
            local list={}; for i=#props.playlist,1,-1 do list[#list+1]=props.playlist[i] end
            props.playlist=list
        elseif args[1]=='playlist-unshuffle' then table.sort(props.playlist,function(a,b) return a.id<b.id end) end
        return true
    end,
    command_native_async=function(args,cb) pending[#pending+1]={args=args,cb=cb}; return #pending end,
    osd_message=function(value) commands[#commands+1]={'osd',value} end,
    abort_async_command=function() end,
    set_mouse_area=function() end,
    set_key_bindings=function(keys,group,flags) assert(flags=='force'); groups[group]=keys end,
    enable_key_bindings=function(group) groups[group].enabled=true end,
    disable_key_bindings=function(group) if groups[group] then groups[group].enabled=false end end,
    add_key_binding=function(key,name,cb) bindings[key]=cb end,
    observe_property=function(name,kind,cb) observers[name]=cb end,
    add_periodic_timer=function(_,cb) timers[#timers+1]=cb end,
    add_timeout=function(_,cb) one_shots[#one_shots+1]=cb end,
    register_script_message=function(name,cb) messages[name]=cb end,
    register_event=function() end,
}
package.loaded.mp=mock
package.loaded['mp.utils']={parse_json=utils.parse_json,shared_script_property_set=function(key,value) legacy_theme_writes=legacy_theme_writes+1; props['shared-script-properties/'..key]=value end,split_path=utils.split_path,file_info=function(path)
    return {is_file=path:sub(1,7)=='/media/'}
end}
local function key(group,name,event)
    assert(groups[group].enabled,group..' should be enabled')
    for _,entry in ipairs(groups[group]) do
        if entry[1]==name then
            local cb=event and event.event=='down' and entry[3] or event and event.event=='up' and entry[4] or entry[2]
            cb(); return
        end
    end
    error('unknown key '..name)
end
local function pointer(x,y)
    mouse_x,mouse_y=x,y; bindings.mouse_move()
end
local function click(x,y)
    pointer(x,y); key('jwm-panel-mouse','MBTN_LEFT',{event='down'}); key('jwm-panel-mouse','MBTN_LEFT',{event='up'})
end
local ok,err=pcall(function()
    local source=debug.getinfo(1,'S').source:gsub('^@','')
    dofile(utils.split_path(source)..'ui.lua')
    messages['jwm-queue']()
    assert(overlay.data:find('Track 1.flac',1,true))
    assert(not overlay.data:find('Track 8.flac',1,true),'only one page is rendered')
    key('jwm-panel-keys','DOWN'); key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==1)
    click(911,356)
    assert(overlay.data:find('Track 8.flac',1,true))
    assert(not overlay.data:find('Track 1.flac',1,true))
    key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==8,'next page preserves relative row')
    click(873,356); key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==1)
    local full_playlist=props.playlist
    props.playlist={}
    for i=1,10 do props.playlist[i]=full_playlist[i] end
    observers.playlist()
    click(911,356)
    assert(overlay.data:find('Track 4.flac',1,true))
    assert(overlay.data:find('Track 10.flac',1,true))
    key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==4,'partial page preserves relative row')
    click(911,356); key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==4)
    click(873,356); key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==1)
    props.playlist=full_playlist; observers.playlist()
    for _=1,10 do key('jwm-panel-keys','DOWN') end
    key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==11)
    key('jwm-panel-keys','ESC'); assert(not groups['jwm-panel-keys'].enabled)
    -- A current entry beyond the first page is focused without writing to
    -- playback. Duplicate display names still represent distinct entries.
    for _,entry in ipairs(props.playlist) do entry.playing=false end
    props.playlist[246].playing=true
    props.playlist[246].filename=props.playlist[1].filename
    for row,entry in ipairs(props.playlist) do entry.current=row==1 end
    assert(props.playlist[1].current and props.playlist[1].id~=props.playlist[246].id)
    props['playlist-pos']=0
    props.pause=true
    messages['jwm-queue']()
    assert(overlay.data:find('240–246 / 300',1,true),'opening reveals the active page')
    assert(props.pause and props['time-pos']==30 and props['playlist-pos']==0)
    assert(props.playlist[246].playing,'view must not interrupt the active occurrence')
    key('jwm-panel-keys','ENTER'); assert(props.playlist[props['playlist-pos']+1].id==246)
    props.pause=true
    key('jwm-panel-keys','END')
    assert(overlay.data:find('294–300 / 300',1,true),'End reveals the final queue rows')
    assert(props.pause and props['playlist-pos']==245 and props['time-pos']==30)
    key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==299)
    key('jwm-panel-keys','HOME')
    assert(overlay.data:find('1–7 / 300',1,true),'Home reveals the first queue rows')
    assert(props['playlist-pos']==299)
    key('jwm-panel-keys','ENTER'); assert(props['playlist-pos']==0)
    -- A playlist change while the panel is open must not replace the row
    -- the keyboard user intends to play, even when filenames are duplicated.
    local intended=table.remove(props.playlist,1)
    table.insert(props.playlist,25,intended)
    props.pause=true
    observers.playlist()
    assert(props.pause and props['playlist-pos']==0,'reorder must not start playback')
    key('jwm-panel-keys','ENTER')
    assert(props.playlist[props['playlist-pos']+1].id==intended.id,'Queue focus must follow the entry ID across a reorder')
    table.insert(props.playlist,1,table.remove(props.playlist,25))
    observers.playlist()

    -- Draw the first hit region, then change the decoder queue without
    -- delivering its observer first. Click still targets the drawn ID.
    key('jwm-panel-keys','HOME')
    pointer(700,128)
    local mouse_target=table.remove(props.playlist,1)
    table.insert(props.playlist,25,mouse_target)
    key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    assert(props.playlist[props['playlist-pos']+1].id==mouse_target.id,'stale hit must resolve moved ID')
    table.insert(props.playlist,1,table.remove(props.playlist,25))
    observers.playlist()

    key('jwm-panel-keys','HOME')
    pointer(700,128)
    local removed=table.remove(props.playlist,1)
    local replacement={id=301,filename=removed.filename}
    table.insert(props.playlist,1,replacement)
    props.pause=true
    local position=props['playlist-pos']
    key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    assert(props.pause and props['playlist-pos']==position,'removed hit must not activate identical filename')
    props.playlist[1]=removed
    observers.playlist()
    key('jwm-panel-keys','HOME')
    props.playlist[1]=replacement
    key('jwm-panel-keys','ENTER')
    assert(props.pause and props['playlist-pos']==position,'Enter must not activate an as-yet-unseen fallback row')
    props.playlist[1]=removed
    observers.playlist()

    -- Several mutations can be coalesced into one observer notification, or
    -- an input can arrive before it. Neither changes the focused occurrence.
    key('jwm-panel-keys','HOME')
    local focused_id=props.playlist[1].id
    props.pause=true
    local writes_before=#queue_writes
    for iteration,destination in ipairs({300,2,248,1,299,25}) do
        local source_row
        for row,entry in ipairs(props.playlist) do
            if entry.id==focused_id then source_row=row; break end
        end
        table.insert(props.playlist,destination,table.remove(props.playlist,source_row))
        if iteration%2==1 then observers.playlist() end
    end
    assert(#queue_writes==writes_before and props.pause,'continuous reorder must not write playback state')
    key('jwm-panel-keys','ENTER')
    assert(props['playlist-pos']==24 and props.playlist[25].id==focused_id,'Enter resolves the last position of the same ID')
    table.insert(props.playlist,1,table.remove(props.playlist,25))
    observers.playlist()

    -- Removal before input requires a redraw without activation. A later
    -- deliberate Enter may choose the now-visible replacement, even by name.
    key('jwm-panel-keys','HOME')
    local old=props.playlist[1]
    local new={id=302,filename=old.filename}
    props.playlist[1]=new
    props.pause=true
    writes_before=#queue_writes
    key('jwm-panel-keys','ENTER')
    assert(#queue_writes==writes_before and props.pause,'unseen same-name replacement must not receive Enter')
    key('jwm-panel-keys','ENTER')
    assert(props.playlist[props['playlist-pos']+1].id==new.id and not props.pause,'second Enter chooses the displayed replacement')
    props.playlist[1]=old; observers.playlist()
    props.playlist[1]=new; observers.playlist()
    props.pause=true
    key('jwm-panel-keys','ENTER')
    assert(props.playlist[props['playlist-pos']+1].id==new.id and not props.pause,'observer-first replacement is already displayed')
    props.playlist[1]=old; observers.playlist()

    -- An unavailable position setter must never fall through to unpause.
    key('jwm-panel-keys','HOME')
    props.pause=true
    position=props['playlist-pos']
    writes_before=#queue_writes
    reject_playlist_position=true
    key('jwm-panel-keys','ENTER')
    reject_playlist_position=false
    assert(#queue_writes==writes_before+1 and queue_writes[#queue_writes][1]=='playlist-pos','failed position set must not attempt unpause')
    assert(props.pause and props['playlist-pos']==position,'failed position set leaves playback untouched')

    local function queue_flags(current_row,playing_row)
        for row,entry in ipairs(props.playlist) do
            entry.current=row==current_row
            entry.playing=row==playing_row
        end
        props['playlist-pos']=current_row-1
        props.pause=true
    end
    -- A selected current entry may differ from the decoder's playing entry.
    -- mpv ignores a same-index playlist-pos write; clear only the stale current
    -- pointer first, then require the intended ID to actually become playing.
    queue_flags(1,2); key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    key('jwm-panel-keys','ENTER')
    assert(props.playlist[1].current and props.playlist[1].playing and not props.pause,
        'current != playing must switch the selected occurrence before unpausing')
    assert(queue_writes[writes_before+1][1]=='playlist-current-pos'
        and tonumber(queue_writes[writes_before+1][2])==-1,'clear only the stale current pointer')
    queue_flags(1,1); key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    key('jwm-panel-keys','ENTER')
    assert(#queue_writes==writes_before+2 and queue_writes[writes_before+1][1]=='playlist-pos',
        'already-playing selection must not clear current or restart playback')

    queue_flags(1,2); key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    reject_playlist_current=true
    key('jwm-panel-keys','ENTER')
    reject_playlist_current=false
    assert(#queue_writes==writes_before+1 and queue_writes[#queue_writes][1]=='playlist-current-pos',
        'failed current clear must stop before selection and unpause')
    assert(props['playlist-pos']==0 and props.playlist[2].playing and props.pause,
        'failed current clear preserves the actual playing occurrence')

    writes_before=#queue_writes
    reject_playlist_position=true
    key('jwm-panel-keys','ENTER')
    reject_playlist_position=false
    assert(#queue_writes==writes_before+2 and queue_writes[#queue_writes][1]=='playlist-pos',
        'position failure after clear must not attempt unpause')
    assert(props['playlist-pos']==-1 and props.playlist[2].playing and props.pause,
        'cleared current does not stop or resume the existing playing occurrence')

    queue_flags(1,2); key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    after_queue_current=function() queue_flags(1,2) end
    key('jwm-panel-keys','ENTER')
    assert(not after_queue_current,'client recreation injected between clear and selection')
    assert(#queue_writes==writes_before+2 and queue_writes[#queue_writes][1]=='playlist-pos'
        and queue_writes[#queue_writes][2]=='','same-index race must fail numeric parsing instead of reporting selection success')
    assert(props['playlist-pos']==0 and props.playlist[2].playing and not props.playlist[1].playing and props.pause,
        'recreated stale current must not resume the other playing occurrence')
    queue_flags(2,2); key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    playlist_snapshot_reads=2
    playlist_snapshot_hook=function() queue_flags(1,2) end
    key('jwm-panel-keys','ENTER')
    assert(not playlist_snapshot_hook and #queue_writes==writes_before+1
        and queue_writes[#queue_writes][2]=='','late current change must fail without a same-index no-op')
    assert(props['playlist-pos']==0 and props.playlist[2].playing and props.pause)
    queue_flags(1,1); key('jwm-panel-keys','HOME')

    -- Inject the mutation after the action's fresh native snapshot has been
    -- copied. The core condition must reject its now-outdated ID/index pair.
    local function assert_pause_only_since(first)
        for index=first+1,#queue_writes do
            assert(queue_writes[index][1]=='pause' and (queue_writes[index][2]==true or queue_writes[index][2]=='yes'),
                'invalidated activation may only preserve pause, never write a position or unpause')
        end
        assert(props.pause,'invalidated activation remains paused')
    end
    key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    playlist_snapshot_reads=2 -- items(), then the activation's fresh lookup
    playlist_snapshot_hook=function()
        table.insert(props.playlist,25,table.remove(props.playlist,1))
        props['playlist-pos']=24
    end
    key('jwm-panel-keys','ENTER')
    assert(not playlist_snapshot_hook,'reorder injected at the final lookup boundary')
    assert(props.playlist[25].id==old.id and props['playlist-pos']==24,
        'reorder between lookup and activation must not write the obsolete position')
    assert_pause_only_since(writes_before)
    table.insert(props.playlist,1,table.remove(props.playlist,25)); observers.playlist()

    key('jwm-panel-keys','HOME')
    props['playlist-pos']=1
    for row,entry in ipairs(props.playlist) do entry.current=row==2 end
    writes_before=#queue_writes
    playlist_snapshot_reads=2
    playlist_snapshot_hook=function() props.playlist[1]={id=306,filename=old.filename} end
    key('jwm-panel-keys','ENTER')
    assert(not playlist_snapshot_hook and props.playlist[1].id==306,'replacement injected after the lookup')
    assert(props['playlist-pos']==1,'lookup-to-activation replacement must preserve the playing position')
    assert_pause_only_since(writes_before)
    props.playlist[1]=old; observers.playlist()

    -- The second command independently checks both identity and the current
    -- flag, since another client can edit the queue between the two commands.
    key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    after_queue_position=function()
        props.playlist[1]={id=307,filename=old.filename,current=true}
    end
    key('jwm-panel-keys','ENTER')
    assert(not after_queue_position and queue_writes[writes_before+1][1]=='playlist-pos')
    assert_pause_only_since(writes_before+1)
    props.playlist[1]=old; observers.playlist()
    key('jwm-panel-keys','HOME')
    writes_before=#queue_writes
    after_queue_position=function()
        for row,entry in ipairs(props.playlist) do entry.current=row==2 end
        props['playlist-pos']=1
    end
    key('jwm-panel-keys','ENTER')
    assert(not after_queue_position and props['playlist-pos']==1 and not old.current)
    assert_pause_only_since(writes_before+1)

    -- A stale mouse region is a captured occurrence, including when the
    -- entire queue is cleared or repopulated before its observer runs.
    key('jwm-panel-keys','HOME'); pointer(700,128)
    local saved_queue=props.playlist
    props.playlist={}
    writes_before=#queue_writes
    key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    assert(#queue_writes==writes_before and props.pause,'cleared stale hit must not write playback state')
    props.playlist=saved_queue; observers.playlist()
    key('jwm-panel-keys','HOME'); pointer(700,128)
    props.playlist={{id=303,filename=old.filename}}
    writes_before=#queue_writes
    key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    assert(#queue_writes==writes_before and props.pause,'repopulated stale hit must not play the new occurrence')

    -- The empty UI has no selected identity. Insertion alone must not make
    -- its first Enter activate a row that has never been rendered.
    props.playlist={}; observers.playlist()
    props['playlist-pos']=-1
    props.playlist={{id=304,filename=old.filename}}
    writes_before=#queue_writes
    key('jwm-panel-keys','ENTER')
    assert(#queue_writes==writes_before and props.pause and props['playlist-pos']==-1,'empty-to-insert Enter must only reveal the new row')
    key('jwm-panel-keys','ENTER')
    assert(props['playlist-pos']==0 and not props.pause,'newly displayed row accepts the next Enter')
    props.pause=true
    props.playlist={}; observers.playlist()
    props.playlist={{id=305,filename=old.filename}}; observers.playlist()
    key('jwm-panel-keys','ENTER')
    assert(props['playlist-pos']==0 and not props.pause,'observed insertion is already eligible for Enter')

    -- An entry without an identity cannot be recovered by table equality:
    -- independent get_property_native calls never share the same Lua table.
    props.playlist={{filename=old.filename}}; observers.playlist()
    props.pause=true
    writes_before=#queue_writes
    key('jwm-panel-keys','ENTER')
    assert(#queue_writes==writes_before and props.pause,'missing IDs fail closed instead of matching a row or filename')
    for _,invalid_id in ipairs({-1,.5,math.huge,0/0,9007199254740992,'1; quit'}) do
        props.playlist={{id=invalid_id,filename=old.filename}}; observers.playlist()
        writes_before=#queue_writes
        local command_count=#commands
        key('jwm-panel-keys','ENTER')
        assert(#queue_writes==writes_before and #commands==command_count and props.pause,'invalid IDs must never enter a core command')
    end
    props.playlist={{id=0,filename=old.filename}}; observers.playlist()
    key('jwm-panel-keys','ENTER')
    assert(props['playlist-pos']==0 and not props.pause,'numeric zero is a valid identity')
    props.playlist=saved_queue; observers.playlist()
    key('jwm-panel-keys','HOME')

    key('jwm-panel-keys','ESC'); assert(not groups['jwm-panel-keys'].enabled)
    props.playlist[246].playing=false
    click(682,28); click(700,128); assert(props['playlist-pos']==0)
    props['track-list']={{type='sub',id=7,title='中文 {\\an9}\n字幕'}}
    click(750,28)
    assert(not overlay.data:find('{\\an9}',1,true),'ASS injection escaped')
    click(700,160); assert(props.sid==7)
    click(700,128); assert(props.sid=='no')
    click(828,28); click(700,128); assert(props.hwdec=='no')
    click(700,128); assert(props.hwdec=='auto-safe')
    key('jwm-panel-keys','ESC')
    bindings['Ctrl+Alt+a']()
    assert(overlay.data:find('No audio tracks in this file',1,true))
    key('jwm-panel-keys','ENTER'); assert(props.aid==nil)
    key('jwm-panel-keys','ESC')
    props['track-list']={{type='video',id=1},{type='sub',id=1,title='Subtitle only'},
        {type='audio',id=3,title='Dub',lang='eng',selected=true},
        {type='audio',id=5,title='Dub',lang='jpn'},
        {type='audio',id=9,title='',lang='',codec='aac'}}
    click(828,28)
    assert(overlay.data:find('Audio tracks  ·  3',1,true))
    click(700,160)
    assert(overlay.data:find('3 · eng · Dub',1,true))
    assert(overlay.data:find('5 · jpn · Dub',1,true))
    assert(overlay.data:find('9 · aac',1,true))
    assert(not overlay.data:find('Subtitle only',1,true))
    key('jwm-panel-keys','DOWN'); key('jwm-panel-keys','ENTER'); assert(props.aid==5)
    click(700,192); assert(props.aid==9)
    assert(props['playlist-pos']==0 and props.sid=='no')
    -- The checked track and the actionable keyboard focus must agree on
    -- reopen, even if the active track starts off the first page.
    key('jwm-panel-keys','ESC')
    props['track-list']={{type='video',id=1},{type='sub',id=1}}
    for i=1,10 do
        table.insert(props['track-list'],{type='audio',id=i,selected=i==9})
    end
    props.aid=9
    bindings['Ctrl+Alt+a']()
    key('jwm-panel-keys','ENTER'); assert(props.aid==9,'open focuses the active audio track')
    key('jwm-panel-keys','DOWN')
    key('jwm-panel-keys','ENTER'); assert(props.aid==10)
    props.aid=9
    props['track-list']={}; observers['track-list']()
    key('jwm-panel-keys','ENTER'); assert(props.aid==9,'empty panel cannot switch stale tracks')
    key('jwm-panel-keys','ESC')
    -- Reopening the subtitle picker must not silently switch to Off.
    props['track-list']={}
    for id=1,10 do
        table.insert(props['track-list'],{type='sub',id=id,lang='eng',selected=(id==2 or id==9)})
    end
    props.sid=9
    props.pause=true
    bindings.s()
    key('jwm-panel-keys','ENTER')
    assert(props.sid==9,'reopening Subtitles must focus the active track, not Off')
    assert(props.pause and props['time-pos']==30,'choosing a subtitle must not start or seek playback')
    key('jwm-panel-keys','HOME')
    key('jwm-panel-keys','ENTER')
    assert(props.sid=='no','Home retains explicit access to Off')
    key('jwm-panel-keys','ESC')
    bindings.s(); key('jwm-panel-keys','ENTER')
    assert(props.sid=='no','reopening with subtitles Off preserves Off')
    key('jwm-panel-keys','ESC')
    props.pause=false
    -- Custom transport controls must apply real playback commands.
    click(34,568); assert(props.pause)
    click(76,568); assert(props.mute)
    click(135,568); assert(math.abs(props.volume-50)<.01)
    pointer(135,568); key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    pointer(600,400); key('jwm-panel-mouse','MBTN_LEFT',{event='up'})
    assert(props.volume==100,'drag stays captured outside the original volume region')
    click(487,564); assert(math.abs(props['time-pos']-60)<.1)
    pointer(487,564); key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    pointer(20,400); key('jwm-panel-mouse','MBTN_LEFT',{event='up'})
    assert(props['time-pos']==0,'seek drag clamps to start')
    props['time-pos']=30
    click(738,582)
    assert(overlay.data:find('100ms',1,true))
    pointer(487,564); key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    assert(props['time-pos']==30,'fine scrub anchors instead of jumping')
    pointer(499,564); assert(math.abs(props['time-pos']-30.2)<.0001)
    pointer(481,564); key('jwm-panel-mouse','MBTN_LEFT',{event='up'})
    assert(math.abs(props['time-pos']-29.9)<.0001)
    props['track-list']={{type='video',id=1,selected=true}}
    bindings['Ctrl+Shift+DOWN']()
    assert(overlay.data:find('Frame',1,true))
    bindings['Ctrl+Shift+RIGHT']()
    assert(commands[#commands][1]=='frame-step')
    bindings['Ctrl+Shift+LEFT']()
    assert(commands[#commands][1]=='frame-back-step')
    pointer(487,564); key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    pointer(495,564)
    assert(commands[#commands][1]=='frame-step')
    now=now+.05
    pointer(487,564); key('jwm-panel-mouse','MBTN_LEFT',{event='up'})
    assert(commands[#commands][1]=='frame-back-step')
    local prior_time=props['time-pos']
    props['time-pos']=119.97; props['container-fps']=24
    props['loop-file']='inf'; defer_frame_step=true
    bindings['Ctrl+Shift+RIGHT']()
    assert(commands[#commands][1]=='frame-step','VFR tail may have another frame')
    assert(props['keep-open']=='always' and props['loop-file']=='no' and not props.pause)
    local step_count=#commands
    bindings['Ctrl+Shift+RIGHT']()
    assert(#commands==step_count,'wait for the active native frame step')
    set('pause',true)
    assert(props['keep-open']=='no' and props['loop-file']=='inf' and props['ab-loop-count']=='inf')
    local old_poll=one_shots[#one_shots]
    bindings['Ctrl+Shift+RIGHT']()
    assert(not props.pause and props['keep-open']=='always')
    props.pause=true -- native false/true coalesced; no property callback
    old_poll()
    assert(props['keep-open']=='always','a stale timer cannot restore a newer step')
    one_shots[#one_shots]()
    assert(props['keep-open']=='no' and props['loop-file']=='inf','coalesced pause is restored')
    step_count=#commands
    props['eof-reached']=true
    bindings['Ctrl+Shift+RIGHT']()
    assert(#commands==step_count,'do not step forward past EOF')
    bindings['Ctrl+Shift+LEFT']()
    assert(commands[#commands][1]=='frame-back-step','can back-step from held EOF')
    props['eof-reached']=false
    bindings['Ctrl+Shift+RIGHT']()
    assert(not props.pause and props['keep-open']=='always','decoder step is still pending')
    local canceled_poll=one_shots[#one_shots]
    bindings['Ctrl+Shift+DOWN']() -- Frame -> Full
    bindings['Ctrl+Shift+LEFT']() -- ordinary seek cancels a pending frame step
    assert(commands[#commands][1]=='seek' and props.pause,'the replacement seek stays paused')
    assert(props['keep-open']=='no' and props['loop-file']=='inf','the replacement seek restores EOF options')
    local poll_count=#one_shots
    canceled_poll()
    assert(#one_shots==poll_count,'the canceled step cannot schedule another poll')
    bindings['Ctrl+Shift+DOWN'](); bindings['Ctrl+Shift+DOWN']()
    bindings['Ctrl+Shift+RIGHT']()
    assert(commands[#commands][1]=='frame-step' and not props.pause,'a later frame step is accepted')
    set('pause',true)
    props['loop-file']='no'; defer_frame_step=false
    props['time-pos']=prior_time
    props['track-list']={{type='video',id=1,selected=true,albumart=true}}
    observers['track-list']()
    assert(overlay.data:find('10ms',1,true),'cover art is not moving video')
    bindings['Ctrl+Shift+RIGHT']()
    assert(math.abs(props['time-pos']-29.91)<.0001)
    props.seekable=false
    local command_count=#commands
    bindings['Ctrl+Shift+LEFT']()
    assert(#commands==command_count,'unseekable input must not emit a seek')
    props.seekable=true
    bindings['Ctrl+Shift+DOWN']()
    assert(overlay.data:find('Full',1,true))
    click(886,568); key('jwm-panel-keys','DOWN'); key('jwm-panel-keys','ENTER')
    assert(props.speed==.75); key('jwm-panel-keys','ESC')
    click(928,568); assert(props.fullscreen)
    props.pause=false; pointer(100,200); now=5; timers[1]()
    assert(overlay.data=='','timer hides both bars without further mouse movement')
    props.fullscreen=false; observers.fullscreen()
    assert(overlay.data=='','automatic hiding also works in windowed playback')
    pointer(100,200); assert(overlay.data=='','movement in the picture does not reveal bars')
    pointer(100,20)
    assert(overlay.data:find('JWM Player',1,true),'top edge reveals header')
    assert(not overlay.data:find(' / 02:00',1,true),'top edge does not reveal transport')
    now=15; timers[1]()
    assert(overlay.data:find('JWM Player',1,true),'stationary header hover pins it')
    pointer(100,200); now=19; timers[1](); assert(overlay.data=='')
    pointer(135,568)
    assert(not overlay.data:find('JWM Player',1,true),'bottom edge does not reveal header')
    assert(overlay.data:find(' / 02:00',1,true),'bottom edge reveals transport')
    key('jwm-panel-mouse','MBTN_LEFT',{event='down'})
    pointer(500,400); now=24; timers[1]()
    assert(overlay.data:find(' / 02:00',1,true),'drag pins transport beyond its hide deadline')
    key('jwm-panel-mouse','MBTN_LEFT',{event='up'})
    assert(overlay.data=='','release restores automatic hiding')
    set('pause',true)
    assert(overlay.data:find('JWM Player',1,true),'pause keeps automatic controls available')
    bindings.h(); pointer(928,568)
    assert(overlay.data=='','manual hiding overrides pause and edge hover')
    assert(not groups['jwm-panel-mouse'].enabled,'hidden controls have no invisible click targets')
    bindings.h(); assert(overlay.data:find('JWM Player',1,true),'H restores hidden bars')
    set('pause',false); pointer(100,200)
    bindings['Ctrl+h'](); now=30; timers[1]()
    assert(overlay.data:find('JWM Player',1,true),'Always mode ignores idle deadlines')
    bindings['Ctrl+h'](); assert(overlay.data=='','mode cycle supports Hidden')
    bindings['Ctrl+h'](); now=34; timers[1](); assert(overlay.data=='','mode cycle returns to Auto')
    click(828,28)
    assert(overlay.data:find('Top bar  ·  Auto',1,true))
    click(700,288) -- Header: Auto -> Always
    click(700,320) -- Transport: Auto -> Always
    click(700,320) -- Transport: Always -> Hidden
    key('jwm-panel-keys','ESC'); pointer(100,200); now=40; timers[1]()
    assert(overlay.data:find('JWM Player',1,true),'header mode is independent')
    assert(not overlay.data:find(' / 02:00',1,true),'transport stays manually hidden')
    bindings.h(); assert(overlay.data==''); bindings.h()
    assert(overlay.data:find(' / 02:00',1,true),'H restores the last visible policies')
    bindings['Ctrl+h'](); bindings['Ctrl+h']() -- Always -> Hidden -> Auto
    pointer(100,400); assert(not groups['jwm-panel-mouse'].enabled,'picture retains native mouse handling')
    props.playlist={}; messages['jwm-queue']()
    key('jwm-panel-keys','PGDWN'); key('jwm-panel-keys','PGUP'); key('jwm-panel-keys','ENTER')
    props.playlist={{filename='/x/歌曲😀.mp3'}}; observers.playlist()
    assert(overlay.data:find('歌曲😀.mp3',1,true))
    key('jwm-panel-keys','ESC')
    -- Scale both rendering and hit testing using the same canvas transform.
    osd_w,osd_h=480,300; observers['osd-dimensions']()
    click(341,14); assert(groups['jwm-panel-keys'].enabled)
    key('jwm-panel-keys','ESC')
    osd_w,osd_h=560,420; observers['osd-dimensions']()
    click(365,20); assert(groups['jwm-panel-keys'].enabled,'compact music window keeps scaled controls reachable')
    key('jwm-panel-keys','ESC'); osd_w,osd_h=960,600
    props['idle-active']=true; observers['idle-active']()
    assert(overlay.data:find('Drop local files to play here.',1,true))
    bindings.h(); assert(not overlay.data:find('JWM Player',1,true),'idle screen respects manual hiding')
    assert(overlay.data:find('Drop local files to play here.',1,true),'idle open target remains available')
    bindings.h()
    click(480,255)
    assert(pending[1].args.args[1]=='zenity')
    bindings['Ctrl+o'](); assert(#pending==1,'only one chooser at a time')
    pending[1].cb(true,{status=1}); assert(#pending==1,'cancel does not launch a fallback')
    bindings['Ctrl+o'](); pending[2].cb(false,nil)
    assert(pending[3].args.args[1]=='kdialog','missing zenity falls back to kdialog')
    pending[3].cb(true,{status=0,stdout='/media/a ${literal}.mp4\n/media/中文.mkv\n'})
    assert(commands[#commands-1][2]=='/media/a ${literal}.mp4','filenames remain literal arguments')
    assert(commands[#commands][3]=='append')
    local count=#commands
    bindings['Ctrl+o'](); pending[4].cb(true,{status=0,stdout='https://example.com/video.mp4'})
    assert(#commands==count+1 and commands[#commands][1]=='osd','chooser rejects protocols')
    props.playlist={{id=10,filename='duplicate.wav'},{id=20,filename='duplicate.wav',current=true},{id=30,filename='last.wav'}}
    props['playlist-pos']=1; set('idle-active',false); set('pause',true); set('time-pos',30)
    bindings['Ctrl+p']()
    assert(overlay.data:find('Repeat  ·  Off',1,true))
    bindings.r(); assert(props['loop-file']=='inf' and props['loop-playlist']=='no')
    bindings.r(); assert(props['loop-file']=='no' and props['loop-playlist']=='inf')
    bindings.r(); assert(props['loop-file']=='no' and props['loop-playlist']=='no')
    bindings['Ctrl+r']()
    assert(props.playlist[1].id==30 and props.playlist[3].id==10)
    assert(props['time-pos']==30 and props.pause,'reordering preserves playback and pause')
    bindings['Ctrl+r'](); assert(props.playlist[1].id==10 and props.playlist[3].id==30)
    bindings['Ctrl+r'](); props.playlist[4]={id=40,filename='appended.wav'}; observers.playlist()
    assert(overlay.data:find('Queue order  ·  Custom',1,true),'appending after reversal does not falsely claim original order')
    props.playlist[4]=nil; bindings['Ctrl+r']()
    bindings['Ctrl+Shift+s'](); assert(props.shuffle)
    bindings['Ctrl+Shift+s'](); assert(not props.shuffle)
    bindings['Ctrl+Shift+r'](); assert(props['play-direction']=='backward')
    bindings['Ctrl+Shift+r'](); assert(props['play-direction']=='forward')
    set('time-pos',0); bindings['Ctrl+Shift+r']()
    assert(props['time-pos']>119 and props['play-direction']=='backward','reverse starts near end at time zero')
    set('seekable',false); bindings['Ctrl+Shift+r']()
    assert(props['play-direction']=='forward','forward recovery works even when reverse decoding becomes unavailable')
    bindings['Ctrl+Shift+r']()
    assert(props['play-direction']=='forward','nonseekable source refuses reverse playback')
    set('loop-playlist','inf'); props['playlist-pos']=2
    bindings['>'](); assert(props['playlist-pos']==0)
    bindings['<'](); assert(props['playlist-pos']==2)
    local colors={}
    for i=1,8 do colors[i]={.2,.3,.4,1} end
    messages['jwm-theme'](utils.format_json({protocol_version=1,native_colors=colors,font='Sans 18',surface_opacity=.85,config_revision='style-1'}))
    assert(props['user-data/jwm-player/theme-revision']=='style-1','theme completion requires modern applied Lua readback')
    assert(legacy_theme_writes==0,'modern mpv must not call removed legacy API')
    assert(overlay.data:find('664D33',1,true),'RGB semantic colors must adapt to ASS BGR')
    assert(overlay.data:find('\\fnSans',1,true),'player inherits global font family')
    local previous_theme=overlay.data
    messages['jwm-theme'](utils.format_json({protocol_version=1,native_colors={},font='Sans 11',config_revision='invalid'}))
    assert(overlay.data==previous_theme and props['user-data/jwm-player/theme-revision']=='style-1','malformed theme must retain last complete style')
    modern_theme_properties=false
    messages['jwm-theme'](utils.format_json({protocol_version=1,native_colors=colors,font='Sans 18',surface_opacity=.85,config_revision='legacy-style'}))
    assert(legacy_theme_writes==1 and props['shared-script-properties/jwm-theme-revision']=='legacy-style','old mpv fallback requires actual applied style')
    local previous_legacy=overlay.data
    messages['jwm-theme'](utils.format_json({protocol_version=1,native_colors={},font='Sans 11',config_revision='invalid'}))
    assert(overlay.data==previous_legacy and legacy_theme_writes==1 and props['shared-script-properties/jwm-theme-revision']=='legacy-style','invalid legacy update cannot publish receipt')
    -- A modern installation has no helper at all, not merely an unused stub.
    package.loaded['mp.utils'].shared_script_property_set=nil
    modern_theme_properties=true
    messages['jwm-theme'](utils.format_json({protocol_version=1,native_colors=colors,font='Sans 18',surface_opacity=.85,config_revision='modern-no-helper'}))
    assert(props['user-data/jwm-player/theme-revision']=='modern-no-helper')

end)
package.loaded.mp=real
package.loaded['mp.utils']=utils
if not ok then real.msg.error(tostring(err)); real.commandv('quit',1)
else real.msg.info('JWM UI logic tests passed'); real.commandv('quit',0) end
