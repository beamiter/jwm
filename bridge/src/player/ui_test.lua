-- mpv --no-config --vo=null --ao=null --idle=yes --script=.../ui_test.lua
local real = require 'mp'
local utils = require 'mp.utils'
local bindings, messages, groups, observers, commands, pending, timers = {}, {}, {}, {}, {}, {}, {}
local defer_frame_step, one_shots = false, {}
local modern_theme_properties, legacy_theme_writes = true, 0
local mouse_x, mouse_y, now, osd_w, osd_h = 0, 0, 0, 960, 600
local props = {playlist={}, ['track-list']={}, sid='no', hwdec='auto-safe', fullscreen=false,
    ['idle-active']=false, seekable=true, ['play-direction']='forward', shuffle=false,
    duration=120, ['time-pos']=30, volume=50, speed=1,
    ['keep-open']='no', ['keep-open-pause']='yes', ['loop-file']='no', ['ab-loop-count']='inf'}
for i=1,300 do props.playlist[i]={id=i,filename='/music/Track '..i..'.flac',current=i==1} end
local overlay = {update=function() end,remove=function() end}
local function set(name,value)
    if name=='pause' or name=='shuffle' then value=value=='yes' or value==true end
    props[name]=value
    if observers[name] then observers[name]() end
    return true
end
local mock = {
    create_osd_overlay=function() return overlay end,
    get_time=function() return now end,
    get_osd_size=function() return osd_w,osd_h end,
    get_mouse_pos=function() return mouse_x,mouse_y end,
    get_property=function(name,default) local v=props[name]; if v==nil then return default end; return v end,
    get_property_native=function(name,default) local v=props[name]; if v==nil then return default,'unavailable' end; return v end,
    set_property=set, set_property_number=set,
    set_property_native=function(name,value)
        assert(name=='user-data/jwm-player/theme-revision','use namespaced modern theme receipt')
        if not modern_theme_properties then return nil,'property not found' end
        return set(name,value)
    end,
    commandv=function(...)
        local args={...}; commands[#commands+1]=args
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
    props.playlist[246].playing=true
    props.playlist[246].filename=props.playlist[1].filename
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
    bindings['Ctrl+Alt+s']()
    assert(overlay.data:find('Frame',1,true))
    bindings['Alt+RIGHT']()
    assert(commands[#commands][1]=='frame-step')
    bindings['Alt+LEFT']()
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
    bindings['Alt+RIGHT']()
    assert(commands[#commands][1]=='frame-step','VFR tail may have another frame')
    assert(props['keep-open']=='always' and props['loop-file']=='no' and not props.pause)
    local step_count=#commands
    bindings['Alt+RIGHT']()
    assert(#commands==step_count,'wait for the active native frame step')
    set('pause',true)
    assert(props['keep-open']=='no' and props['loop-file']=='inf' and props['ab-loop-count']=='inf')
    local old_poll=one_shots[#one_shots]
    bindings['Alt+RIGHT']()
    assert(not props.pause and props['keep-open']=='always')
    props.pause=true -- native false/true coalesced; no property callback
    old_poll()
    assert(props['keep-open']=='always','a stale timer cannot restore a newer step')
    one_shots[#one_shots]()
    assert(props['keep-open']=='no' and props['loop-file']=='inf','coalesced pause is restored')
    step_count=#commands
    props['eof-reached']=true
    bindings['Alt+RIGHT']()
    assert(#commands==step_count,'do not step forward past EOF')
    bindings['Alt+LEFT']()
    assert(commands[#commands][1]=='frame-back-step','can back-step from held EOF')
    props['eof-reached']=false
    bindings['Alt+RIGHT']()
    assert(not props.pause and props['keep-open']=='always','decoder step is still pending')
    local canceled_poll=one_shots[#one_shots]
    bindings['Ctrl+Alt+s']() -- Frame -> Full
    bindings['Alt+LEFT']() -- ordinary seek cancels a pending frame step
    assert(commands[#commands][1]=='seek' and props.pause,'the replacement seek stays paused')
    assert(props['keep-open']=='no' and props['loop-file']=='inf','the replacement seek restores EOF options')
    local poll_count=#one_shots
    canceled_poll()
    assert(#one_shots==poll_count,'the canceled step cannot schedule another poll')
    bindings['Ctrl+Alt+s'](); bindings['Ctrl+Alt+s']()
    bindings['Alt+RIGHT']()
    assert(commands[#commands][1]=='frame-step' and not props.pause,'a later frame step is accepted')
    set('pause',true)
    props['loop-file']='no'; defer_frame_step=false
    props['time-pos']=prior_time
    props['track-list']={{type='video',id=1,selected=true,albumart=true}}
    observers['track-list']()
    assert(overlay.data:find('10ms',1,true),'cover art is not moving video')
    bindings['Alt+RIGHT']()
    assert(math.abs(props['time-pos']-29.91)<.0001)
    props.seekable=false
    local command_count=#commands
    bindings['Alt+LEFT']()
    assert(#commands==command_count,'unseekable input must not emit a seek')
    props.seekable=true
    bindings['Ctrl+Alt+s']()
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
