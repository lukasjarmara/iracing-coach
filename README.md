# iracing-coach

An ultra-lightweight Windows **iRacing career pace coach** in a single native `.exe` (Rust):

- **Telemetry-derived turn numbers.** The coach detects sustained cornering from `LatAccel`, filters shallow high-speed kinks, and numbers the resulting turns from the line. Continuous double-apex bends such as Lime Rock’s Big Bend count as one turn. Every brake and lift cue, overlay marker, log line and radio call names its Turn.
- **Metronome countdown beeps.** A strict, even 3-beat countdown `1.00 s -> 0.50 s -> 0.00 s` with warm tones (440 Hz soft pip, 440 Hz, then a mellow 587 Hz **BRAKE**). The reference lap’s elapsed-time table starts the countdown, then the driver’s telemetry clock spaces the beats by 0.50 s. Light brake brushes use the same rhythm with a softer 523 Hz final tone. Corners the reference takes **without braking** (throttle `>= 90%` -> `< 80%`) get a gentle 2-beat **LIFT** cue (`0.50 s -> 0.00 s`, 330 Hz -> 392 Hz), toggled by `include_lift_zones`.
- **Live pedal + steering overlay.** An always-on-top, click-through window shows the last ~7 s of your brake/throttle (solid) over the reference brake/throttle/speed (dashed), and right below it a **dual steering trace** (reference dashed purple, you solid cyan, centered at 0°, ±90° or auto-widened to fit the lap). Right after any corner you can compare braking, throttle *and* turn-in timing / over-turning. One row on top shows your live delta (`-0.24s` / `+0.31s`), the next cue (`T5 LIFT · G4 · 140m`), and the time won or lost in the corner you just left. Radio calls appear in a row of their own.
- **Feet-and-hands race engineer (optional NVIDIA NIM).** After each lap you get ONE short instruction (20 words or fewer) for your worst Turn, e.g. *"Turn 1: brake 5 meters later, hold light brake deeper, and squeeze throttle once as you unwind."*, *"Turn 5: no brake needed—just a brief lift before turn-in."* or *"Turn 3: too much steering—open your hands earlier and let it roll."* It is built from per-turn input diffs (brake point in meters, brake pressure / ABS, unnecessary braking, coasting, throttle double-pumps, excess steering). Apex speeds and speedo numbers are never quoted: the LLM is forbidden to, the JSON it gets contains none, and any reply that mentions km/h, kph, mph or "zone" is replaced by the deterministic local call (also used when no API key is configured).
- **Smart radio timing.** A queued call is only spoken when you are on track and off pit road, on a straight (`|lat G| < 0.25`), off the brakes, traffic is clear (`CarLeftRight <= 1`) **and the next brake/lift cue is at least 4.5 s away**. It never talks into an early Turn 1 after start/finish (Lime Rock's Turn 1 is ~2.5 s after the line): the call waits for the next long straight of that lap. Calls for an older lap are dropped.
- **Garage 61 reference laps.** Use a local CSV, or have the app download and cache the N-th fastest clean lap with telemetry for your exact car and track layout. The combo is identified by iRacing's numeric `CarID` and `TrackID`, matched against Garage 61's `platform` / `platform_id` catalog fields; ambiguous matches are refused rather than guessed.

Telemetry and beeps run at 60 Hz on their own thread, separate from the UI, so overlay rendering can never delay a cue. While driving the app typically uses under 1% CPU and about 30 MB of RAM.

## What's new in 0.23.0

- **Downloaded setups go into iRacing by themselves.** While the app is open, a setup (`.sto`) that you download in your default browser is copied to iRacing's setup folder of the car you are in. When you are not in a car, the app asks which one it is for. Load it in iRacing under **Garage > My Setups**. Setups already there are never overwritten, and `.zip` files have to be unpacked by hand. Garage 61 setups arrive through **Add to my setups** and the Garage 61 agent, without a download.

## What's new in 0.22.0

- **Your best lap is saved while you follow another one.** Until now only laps driven without a picked or Garage 61 lap could become your best lap. Now every faster clean lap is saved, so after **Back to automatic** the coach can beep from it at once, unless your settings name a reference CSV or Garage 61 has a lap for that car and track.

## What's new in 0.21.0

- **Quiet when nobody races.** Under a full-course yellow, on the pace lap and on the cool-down lap the coach does not beep, talk or compare. Those laps never become your best lap. It starts again at the green, and the delta returns at the next start/finish. A local yellow changes nothing.
- **No advice after a spin.** A lap with an incident gets no radio call.
- **Corner losses include the straight after the corner.** A slow exit costs most of its time there. On ten road courses this changed which corner cost the most in 21 of 54 laps. **Entry**, **Exit** and **Straight after** now add up to the figure beside the corner.
- **Your latest recordings, one click away.** The start screen and the arrow next to **Choose another lap** list the last five in iRacing's telemetry folder that have a full lap.
- **One odd lap no longer spoils "Your laps vary".** The minimum speed there is now the usual spread, like braking, not the gap between your slowest and fastest.

## What's new in 0.20.0

- **The debrief opens against the lap you practiced with.** When you picked a lap for the beeps, the recording opens with that lap as A and your fastest clean lap as B, under the driver's name when it is a Garage 61 file. A lap picked after the recording is not used, and lap A can be changed as before.
- **Off the brake.** The corner panel says how many meters earlier or later you let go of the brake, next to where you started braking. It is left out when either lap braked twice in the corner.

## What's new in 0.19.5

- **No more silent corners.** Two braking points less than 3.5% of a lap apart counted as one, and the second got no beep, even after seconds flat out. They now count as one only when the reference stays off full throttle in between.
- **No dry braking points in the rain.** When iRacing declares the track wet, the coach puts the Garage 61 lap it found aside and follows your best wet lap. A lap you picked yourself stays.
- **A lap from another track is refused.** **Lap file…** compares the length of the lap with the track. A reference CSV from the settings is skipped on tracks it does not fit.
- **The coach keeps going, and stops when it should.** A failed attempt to keep the overlay on top no longer ends the beeps. After an iRacing crash the overlay no longer stays frozen. A coach whose main window was killed stops too, so it cannot beep along with the next one.

## What's new in 0.19.4

- **Pick the lap for the beeps while you're in the car.** As soon as you're in a car on a track, a bar under the top bar shows the car, the track and the lap the beeps follow. **Pick a Garage 61 lap** opens that car and track on Garage 61; the CSV you download is used right away. **Lap file…** takes a CSV you already have. **Back to automatic** undoes it.
- **Charts are full height again.** Since 0.19.1 the lap-time chart of your session squeezed the telemetry charts to half height. It is now in the sidebar under the charts list, and the charts scroll before they get smaller than three quarters of their height.
- **No beeps from the out lap.** Without another lap to follow, the coach used your first clean lap, even the one straight out of the pits. It now waits until you've driven half a lap off pit road before a lap can count.

## What's new in 0.19.3

- **Updates clean up after themselves.** Each update could leave the old version beside the app as `.iracing-coach.….exe`. The app now deletes old versions when it starts, also the ones already there.

## What's new in 0.19.2

- **Settings are in Documents.** `config.json`, the cache and `coach.log` are now in `Documents\iRacing Coach` instead of beside the exe. The first start moves the ones you have. If Windows does not let the app write there, they stay where they are.
- **Only your default browser counts for downloads.** That is the browser **Open Garage 61** uses, so the app waits in the download folder set in it, or in Downloads if none is set.

## What's new in 0.19.1

- **Downloaded laps are found where your browser saves them.** The app only looked in the Windows Downloads folder, so a lap saved anywhere else never opened. It now also uses the download folders set in Chrome, Edge, Brave and Firefox, and **Fastest laps** shows where it is waiting.
- **Compare looks at your session, not at one lap.** It also loads up to nine other clean laps of the same session, so the median loss, the laps slower, how much your laps vary and the lap times say something. With only one lap, the columns and charts that need more are left out.
- **Kept laps show the driver's name** instead of the whole file name.

## What's new in 0.19.0

- **Compare your fastest lap with another driver's.** **Fastest laps** next to each track now ranks your lap among your teammates', and **Compare** opens one of theirs against yours. For anyone else's lap, **Open Garage 61** goes straight to the laps of that track and car. Download the CSV of the one you want while the list is open: the app finds it in Downloads, comes to the front with it against yours and keeps it in the list for that car and track. **Choose a CSV…** takes a file you already have. No recording has to be open. Garage 61 gives apps no laps of drivers outside your teams unless it approves the app for that.
- **Your laps are split into sessions.** Practice, qualifying and race each have their own heading, the latest session first.
- **Your fastest lap stands out.** Its time is next to the track, and the lap itself is highlighted at the top when you open the track. The list starts with all tracks folded.
- **You can tell the pedals of two laps apart.** Throttle and brake are separate charts now, with lap A in blue and lap B in orange like everywhere else, and a yellow glow where ABS was on. With **Split pedals** off they share a chart, where lap A is now only shaded.
- **Use as lap A** only shows for laps from the track that is open.
- **Lap times of Garage 61 laps are exact.** They were estimated from the speed and could be a tenth off.
- **A Garage 61 lap shows its track and car** in the top bar instead of a long ID.

## What's new in 0.18.2

- **My recent laps are the recent ones.** The Garage 61 popup listed the 15 fastest laps of a few tracks in no order, so a short track from last week could hide everything since. It now lists the last 8 combinations of track and car you drove, the latest on top and unfolded. Each has all your clean laps from the period the list covers, the newest first and the fastest marked. Click a track to see its laps.
- **Garage 61 laps no longer say "No complete lap" at random.** Garage 61 leaves out the first sample after the start/finish line, and the check for whole laps was too strict for that. It turned away about 4 in 10 laps, also as lap A.
- **A lap on its own starts at the first turn.** With no other lap to compare, the full lap always picked the last turn.
- **Fastest laps can be opened without a recording.** Its rows had no button until a recording was open.
- **Choose another lap opens what you used last.** The new button in the top bar goes straight to your Garage 61 laps or to the file picker, whichever the last lap came from, also after a restart. The arrow next to it has the other ways. The start screen puts the last used one first.

## What's new in 0.18.1

- **Reliable in-app updates.** Update checks now read a `latest.json` manifest from GitHub's download CDN instead of the rate-limited GitHub API (falling back to the API only if missing), check every 30 minutes instead of every 6 hours, and retry failed checks after 30 s, 2 min and 10 min.
- **Check for updates on demand.** The top bar shows your installed version (e.g. `v0.18.1`); click it any time to check for updates. Failed checks show why they failed instead of staying silent, and failed installs offer **Try again** and **Open release page**.
- **Safer Windows installs.** The live coach keeps running during the download and pauses only while the exe is swapped, retrying briefly if Windows Defender holds a scan lock on the new file.

## What's new in 0.18.0

- **Values sit next to each chart's name**, A and B always in the same place, and one line marks the cursor through all the charts. The part of the lap that belongs to the open corner is highlighted.
- **Gap is on from the start** and uses the whole height of its chart. **Default** brings back gap, speed, pedals and steering.
- **Sort the corner losses** by track order, by your median against lap A, or by lap B: click the column's header.
- **Corners open from the map too.** **Zoom to T7** and **Full lap** say what they do. The corner panel also shows how much your braking point and minimum speed vary from lap to lap, and links to your fastest clean lap there when it beat A and isn't already B.
- **Lap times.** Point at a lap for its exact time. The line breaks where a lap is missing.
- **Garage 61.** The popup is smaller, with your laps and the fastest ones in groups. When Garage 61 does not let your token open a lap, it says so instead of asking for a new token.
- **The debrief says which lap the in-car overlay uses**, also when it is the CSV from **Settings**. You can now browse for that CSV.
- **Overlay.** The next cue fills with colour when its countdown starts. Without a reference lap there is no empty space for beeps.

## What's new in 0.17.0

- **The corner that costs you most is open from the start.** In a wide enough window the map, corner losses and the corner's details sit side by side: where lap B loses the time, and what you did differently there. Click another turn to zoom in to it.
- **Charts you can read.** Every chart has its name, unit and scale. The charts over distance mark the turns and show the values at the cursor. The speed chart shades the range of your clean laps. Corner losses count the corner itself; the straight after it is a figure of its own. The charts, the lap times too, grow to fill the window.
- **The mouse's back button** goes back through every zoom of the charts, up to the full lap.
- **Lap times of the stint** are a chart with times and lap numbers, next to your theoretical best.
- **Fewer buttons.** Recordings, the sample and the watched folder are under **Open**.
- **Garage 61 laps open in a popup.** It lists your recent laps right away, instead of pushing the charts down. The fields for a lap ID and a second token are gone.
- **Connecting to Garage 61 works.** The sign-in button always ended in *Mismatch in protocol scheme*. **Garage 61** now takes your personal access token instead, checks it with Garage 61 and saves it for the coach too. **Get a token** opens the page that shows it.
- **Overlay.** Radio calls no longer squeeze the other numbers, cue names stay readable over the marks, and without a reference lap it says so. What the lines mean is explained in **Settings**.
- **Buttons look and act like buttons.** They light up under the pointer and when pressed, and the pointer turns into a hand over everything you can click. Ticked boxes are blue.
- **Lockups are only mentioned when one cost you time.**
- **Clearer messages.** Loading, a broken file and a recording without a complete lap each have their own screen or message, with what to do next.

## What's new in 0.16.0

- **Fuel per lap and for a race, in the debrief.** The panel under the charts list shows the median burn of your clean laps and the fuel for a race of any length plus one spare lap, e.g. `Race 45 min  71.5 L (38+1)`. Hover for your highest burn.
- **Force feedback clipping.** `FFB clip` is how much of your cornering was at the limit of the force feedback, where you can't feel the front tires any more. When a higher Max Force would help, it says how high, e.g. `23.7% → ≥43 N·m`. Of 18 real recordings with enough cornering, 3 clipped more than 1% of the time. Some cars and settings clip well below Max Force, so it reads iRacing's own output signal when the recording has it.

## What's new in 0.15.0

- **New recordings are found when OneDrive has your Documents folder.** The app only looked in `Documents` under your user folder, so nothing opened by itself after a stint. It also starts before your first recording now, when iRacing has not made the `telemetry` folder yet, and waits until iRacing closes the file instead of loading a session while you sit in the garage.
- **Reopening the window loads only the latest recording.** After several stints minimized, it used to load every one of them in turn.
- **Closing the Garage 61 sign-in tab no longer freezes the window.** The sign-in listener now times out after two minutes instead of waiting forever.
- **Speed and gear charts fit fast cars and hairpins.** Cars above 280 km/h, hairpins below 40 km/h and 7th or 8th gear are no longer cut off.
- **Fixes.** A lap spent in the garage or towed no longer shows up as a broken trace. Laps with two samples right on the start/finish line are no longer rejected or marked DNF. **Use lap A** stays hidden when a recording has no complete laps. Leaving the car also clears the live pedal traces and beep dots on the overlay. A lap that beat or matched the reference in every corner no longer asks NVIDIA NIM for a correction.

## What's new in 0.14.0

- **A Garage 61 lap from another track or car can't become your reference.** A lap from another track or layout is refused, judged by its position. A lap from another car can still be compared, but **Use lap A** stays off.
- **An imported Garage 61 lap stays when you switch session.** It used to disappear between practice, qualifying and race. Importing another one after swapping A and B no longer compares the lap with itself.
- **No double beep after a reset.** Jumping to a spot just before a braking point could play the same beep twice.
- **Lifts over the start/finish line count as one.** Such a lift was missed, or got a LIFT cue although the reference brakes after the line.
- **The overlay clears when you leave the car.** It kept the last speed, delta and cue in the garage.
- **Garage 61 laps refresh daily with the all-time filter too.** The first one was kept forever, even after a change of account.
- **Two settings windows no longer undo each other.** Saving writes only what you changed in that window.

## What's new in 0.13.0

- **Brake bias, TC, ABS and anti-roll bars in "B vs A".** When you changed a setting between the two laps, the debrief shows both values, e.g. `Brake bias  A 57.5 · B 56.0 %`.
- **Updating starts the app once.** The **Update** button opened the new version twice. Updating from 0.5.0 or older still does; close one of them.
- **One coach, however many windows.** A second app window used to start a second coach, and every beep sounded twice. Now it says `Coach in another window`.
- **The coach recovers after you fix its settings.** After three failed starts it stayed stopped even when you saved working settings.
- **Beeps from a picked lap match the recording more closely.** Very short touches of the brake are now judged by time, not by the number of points in the lap.
- **No made-up delta when you join just past the line.** Standing there used to count as time lost for the whole lap.
- **More Garage 61 laps load.** A lap whose position was a hair outside 0–100% at the line was refused.
- **The overlay finds its own window** when another iRacing Coach window is open.

## What's new in 0.12.0

- **Turn numbers stay put.** A slight kink could count as a turn on one lap and not on the next, so T6 became T7 with a new reference lap or another lap A. The turns found first for a car and track are now kept (`cache/turns_car_<CarID>__track_<TrackID>.json`) and the beeps, the radio and the debrief window all use them. In 14 real stints, 17% of braking points had a different turn number from lap to lap; now 1%.
- **Exit speed in the corner panel.** Next to the minimum speed, e.g. `Speed: min -8.2 · exit -8.6 km/h`. In 44 corners from real stints it said more about the time through the corner and the straight after it than any other number we checked.

## What's new in 0.11.0

- **Your best lap is kept for next time.** Without a Garage 61 or chosen lap, the coach now starts from your best lap of earlier sessions, so beeps and delta work from the first corner. Dry and wet laps are kept apart, and the coach switches when iRacing declares the track wet or dry.

## What's new in 0.10.0

- **Coaching without a reference lap.** When there is no Garage 61 or chosen lap for your car and track, your own best lap becomes the reference. Beeps, live delta and corner times start after your first full lap without an incident, radio calls one lap later. Every faster lap replaces it, it carries over from practice to the race, and a Garage 61 lap takes over once it is found.

## What's new in 0.9.0

- **Your line against lap A.** Open a corner to see how many meters wider or tighter lap B was on entry, at the apex and on exit, e.g. `Line: entry same · apex 3.9 m wider · exit same`. The *Line (B − A)* chart shows it for the whole lap. Both laps need GPS position.
- **Gears.** The corner panel says when the two laps were in different gears at the slowest point.
- **Caution laps are left out.** Laps under a full-course caution carry the badge `FCY` and no longer count as clean. Local yellow flags on road courses don't exclude a lap.

## What's new in 0.8.0

- **Balance is measured against your own car.** The chart used one steering ratio for every car, so most cars looked like they understeered nearly everywhere. It now learns from your laps how much steering your car needs, and shows in degrees how far you were from that: plus is oversteer, minus understeer. The track trace colors the largest tenth. In 13 recordings from 9 cars it picked out the biggest rear slides better than before every time. Recordings without a measured yaw rate and lateral g no longer get a made-up balance.

## What's new in 0.7.0

- **Track temperature and fuel for both laps** under *B vs A*, and next to each lap in the Garage 61 list, so you see when a gap is partly the conditions.
- **ABS on the brake trace.** The parts where ABS was working are amber in the debrief too.
- **The gap chart fits what you zoomed into** and has a scale. The steering chart has one as well.
- **Braking points belong to the right corner.** A brake dab earlier on the straight could count as the braking point, so the corner panel sometimes said you braked hundreds of meters earlier or later. *Brake ±m* showed ±0.0 when you were already braking where the corner began; it now measures the real spread.
- **Fixes.** A Garage 61 file that starts just before the line or runs past it can be opened and overlaid. A damaged file shows an error instead of loading forever.

## What's new in 0.6.0

- **Time won or lost in each corner, live.** After every corner the overlay shows e.g. `T4 +0.12s` for 4 s. Your brake trace turns amber while ABS is working.
- **Where a corner was lost.** Open a corner in the debrief to see lap B against lap A on entry, on exit and down the straight after it, how many meters earlier or later you braked and got back on the throttle, the minimum speed and the time in ABS. When another lap was faster there than lap A, one click makes it lap B.
- **Same turn numbers everywhere.** The debrief now numbers turns like the beeps and the radio do. Turn names sit above the charts.
- **Charts line up** with each other, the steering chart fits hairpins, the gap chart starts from zero at the opened corner, and the combined pedal chart shows lap A's brake.
- **Lap times match iRacing.** Debrief laps were about 0.016 s short; they are now timed from line to line. On 185 real laps the typical difference from iRacing's own time is 0.0004 s.
- **Good laps are no longer dropped.** Around the line iRacing sometimes reports a position just under 0 or over 1. The debrief took that for a tow, and the live coach threw away the lap you had just finished.
- **Fixes.** An unfinished lap is never the reference, even when only its last few percent are missing or it ends in the pits, and neither is a Garage 61 file that is cut short. After a reset the full attempt at a lap is kept. The first race lap is left out also when the pace lap was recorded. "Gain available" counts from your own best lap, whichever lap is A. A braking point or lost time no longer counts for two corners in the radio call, ABS and coasting times are right with a lap picked in the debrief, and "off ABS" is only said when the reference lap has ABS data. The car name is always yours. Settings changes apply without a restart.

## What's new in 0.5.0

- **Lockups that cost you time, in the debrief.** Under the corner losses, e.g. `Lap 7 · T3 · +0.60s · FL locked 0.97s`. Click one to open that lap there. Most big lockups cost nothing, so one is listed only when the lap was also at least 0.15 s, and twice your usual spread, slower through that stretch than the median of your other laps. It needs an `.ibt` with wheel speeds (some cars' files have none) and five full laps; otherwise the debrief says why lockups were not checked.
- **The live lockup and wheelspin marks are gone.** They marked too many harmless lockups, and without wheel speeds they missed most real ones.

## What's new in 0.4.0

- **Smaller overlay.** Delta, next cue and status share one row, and a radio call replaces the status for 12 s; the default size is 480×220.
- **60 fps overlay** by default, matching iRacing's 60 Hz telemetry. **Settings → Redraw at 60 fps** switches an older config to it.

## What's new in 0.3.0

- **One app.** Double-clicking `iracing-coach.exe` opens the main window with the post-session debrief (`.ibt` and Garage 61 laps: corner losses, sessions, tows/DNF/out- and in-laps, slipstream laps, zoomable traces). The live coach starts by itself when iRacing starts and stops when iRacing closes. Its status and settings are in the top bar.
- **Minimize and forget it.** A minimized main window does no work, and when iRacing is not running nothing polls except a two-second check for the sim.
- **Your lap against any lap, in sync with the beeps.** The overlay shows the reference lap over yours, looking further ahead. A tick marks where the reference hears each countdown beep and a dot marks where you heard it, so a beep that lands off its tick shows up immediately. In the debrief, **Use lap A** in the Laps panel makes any lap (your own or a Garage 61 lap) the overlay reference for that car and track; **Use Garage 61 lap** goes back to the automatic one. Turn it off in **Settings → Show the reference lap and beep marks**.
- **Settings** sits at the right end of the top bar.
- **In-app updates.** When a newer release exists, the top bar shows **Update to vX.Y.Z** and the window title says *update available*. One click downloads the new exe, checks it against the release's SHA-256, replaces the running exe and restarts. The coach keeps running during the download. `config.json` is kept. Otherwise the top bar shows the version you have; click it to check for updates.

## What's new in 0.2.0

Fixes from live, track-tested driving on Windows:

1. **Overlay always visible over iRacing**: solid OpenGL surface + Win32 layered alpha / click-through / periodic `HWND_TOPMOST` instead of eframe transparency (which did not composite over DX11). Taskbar entry kept.
2. **Turn 1, Turn 2...** instead of numbered braking events; nothing says "Zone" any more.
3. **Even metronome beeps** (reference-time based, 3 beats, warm tones) and new **LIFT** cues.
4. **Steering trace** (reference vs. you) under the pedal trace.
5. **Feet-and-hands radio calls** for the worst Turn; apex speed numbers are banned.
6. **Radio never talks into a cue**: needs >= 4.5 s to the next brake/lift point (no more speaking into Lime Rock's Turn 1 right after start/finish).

## Quick start

1. Download `iracing-coach.exe` from the [latest release](https://github.com/lukasjarmara/iracing-coach/releases/latest), or build it yourself (see below). Later versions install from the app's **Update** button.
2. Run iRacing in **Borderless Windowed** mode: *Options → Graphics*, **uncheck "Fullscreen"** and **uncheck "Border"**. The locked overlay passes clicks through to the sim.
3. Double-click `iracing-coach.exe`. Without a `config.json` the top bar says *Coach needs setup*: click **Settings**, then enter a Garage 61 token for automatic lap downloads or choose a local reference CSV. The NVIDIA key is optional. **Save** creates `config.json` in `Documents\iRacing Coach`.
4. Leave the window open or minimized. The coach (overlay, beeps, radio) runs while iRacing runs. Its output goes to `coach.log` in the same folder.

Other launch options from the folder containing the exe:

```powershell
iracing-coach.exe                                  # main window; coach runs with iRacing
iracing-coach.exe --live                           # coach only: overlay + beeps + radio
iracing-coach.exe debrief stint.ibt                # debrief in the terminal (.ibt or Garage 61 .csv)
iracing-coach.exe --setup                          # open settings and save without starting live coaching
iracing-coach.exe --unlock-overlay                 # drag/resize the overlay, click "Save position"
iracing-coach.exe --beeps-only --ref fast.csv      # just the countdown, local reference lap
iracing-coach.exe --no-overlay                     # beeps + radio, console output only
iracing-coach.exe --offset 8                       # cue 8 m before the reference brake point
```

### Testing without iRacing

```powershell
# Replay your Garage 61 lap into the live overlay (loops; --replay-speed 2 for 2x)
iracing-coach.exe --replay my_lap.csv --ref fast_lap.csv

# CLI only: prints every cue, the corner-by-corner comparison JSON and the radio call
iracing-coach.exe --replay my_lap.csv --ref fast_lap.csv --headless
```

## CLI

| Flag | Meaning |
| --- | --- |
| *(none)* | Main window: debrief, coach status, updates; the coach starts with iRacing |
| `debrief <files>` | Corner-by-corner debrief of `.ibt` files or Garage 61 CSVs in the terminal (`--g61-lap <id>`, `--g61-ref <csv>`, `--g61-list` with `GARAGE61_TOKEN`) |
| `--live` | Live iRacing coach without the main window |
| `--replay <lap.csv>` | Replay a Garage 61 CSV instead of reading iRacing |
| `--ref <ref.csv>` | Reference lap. Overrides `reference_csv` and the Garage 61 download. With `--replay` and no reference, the replayed lap is used. |
| `--headless` | With `--replay`: no window and no audio. The lap is processed instantly and the results are printed. |
| `--replay-speed <x>` | Overlay replay speed |
| `--beeps-only` | Countdown only: no overlay, no radio |
| `--no-overlay` | No window |
| `--offset <m>` | Cue offset in meters (default 4.0 while learning a track); converted to lap % and applied to the reference-time countdown |
| `--config <path>` | Config file (default `Documents\iRacing Coach\config.json`) |
| `--setup` | Open Settings (overlay options, Garage 61 token, reference CSV, NVIDIA key) |
| `--unlock-overlay` | Makes the overlay movable and resizable instead of click-through, and adds a "Save position" button |

## Configuration (`config.json`)

The file is in `Documents\iRacing Coach`. Setup saves entered keys locally in it. `GARAGE61_TOKEN` and `NVIDIA_NIM_API_KEY` environment variables take precedence at runtime.

| Key | Default | |
| --- | --- | --- |
| `garage61_token` | `""` | Garage 61 personal access token (`Authorization: Bearer`). The API only returns laps visible to this token's account (your own laps and laps shared with your teams), so the reference comes from that pool. |
| `nvidia_nim_api_key` | `""` | Empty = local fallback radio calls |
| `nvidia_nim_model` | `meta/llama-3.3-70b-instruct` | |
| `brake_offset_m` | `4.0` | Cue this many meters before the reference brake point |
| `min_brake_pct` | `12.0` | Brake % that counts as braking |
| `min_gap_pct` | `0.035` | Merge brake events closer than this fraction of a lap (trail-brake taps) |
| `include_light_zones` | `true` | Beep for light brake brushes (peak brake under 30%) |
| `include_lift_zones` | `true` | Beep the 2-beat LIFT cue for corners the reference takes with only a throttle lift |
| `corner_min_lat_g` | `0.55` | Sustained lateral G that makes a corner (Turn numbering). Applies to a car and track you already drove after you delete its `turns_car_*.json` in `cache_dir`. Turns first found by the debrief always use `0.55` |
| `enable_beeps` | `true` | |
| `enable_voice_coach` | `true` | Speak radio calls with Windows TTS |
| `g61_target_rank` | `5` | Rank among returned clean driver bests with visible telemetry. If the selected lap is unavailable, the coach tries nearby ranks. |
| `g61_max_age` | `-1` | Current season (`-1`), last two seasons (`-2`), last N days (positive), or all time (`null`). The search widens if the date filter finds no usable laps. |
| `reference_csv` | `null` | Always use this local CSV, except for a car and track where a lap was picked with **Use lap A** (`cache/chosen_car_<CarID>__track_<TrackID>.csv`) |
| `cache_dir` | `cache` | A folder beside `config.json`, or a full path. Stores your own best laps (`own_car_<CarID>__track_<TrackID>.csv`, wet ones end in `__wet.csv`; delete one to start over) and downloads by car, track, rank, and age filter. With a Garage 61 token, downloads are refreshed when a combo loads after 24 hours. Old car/track-only files are available offline. |
| `open_from_garage61` | `false` | Set by the app: whether the last lap opened in the debrief came from Garage 61 |
| `overlay.*` | | `x`, `y`, `width`, `height` (default 480×220), `fps` (repaint rate while on track, default 60; ~4 Hz while disconnected), `trace_seconds`, `background_alpha` (whole-window opacity on Windows, default `215`, clamped to `120..255` so it can never become invisible), `show_reference` (reference lap and beep marks, default `true`) |

## How it works

| Module | |
| --- | --- |
| `src/irsdk.rs` | Opens `Local\IRSDKMemMapFileName` (`OpenFileMappingW` and `MapViewOfFile`) and waits on `Local\IRSDKDataValidEvent`. Parses and validates `irsdk_header` (112 bytes, `ver >= 2`, every offset/length checked against the committed, readable mapping) and `irsdk_varHeader` (144 bytes each). Copies the latest `varBuf` (highest `tickCount`) with volatile reads and re-checks its tick; on a torn read it re-reads the header and picks the newest buffer again. Session YAML is only accepted if `sessionInfoUpdate` did not change during the copy, and is parsed structurally for `WeekendInfo` (`TrackID`, `TrackDisplayName`, `TrackLength`) and the player's `DriverInfo.Drivers` entry (`CarIdx == DriverCarIdx`: `CarID`, `CarScreenName`). On other operating systems this is a stub. |
| `src/garage61.rs` | Resolves car and track IDs, fetches clean laps, and validates downloads before caching them. Requests honor `Retry-After` across car and track changes. Other failed lookups retry with bounded backoff. |
| `src/telemetry.rs` | CSV parsing, reference coverage validation (`<= 5%` to `>= 95%` of the lap, monotonic, no big gaps), corner detection from `LatAccel` (Turn 1..N), circular brake detection (braking across start/finish is one cue), lift detection, cue → Turn assignment, a 1000-bucket distance lookup (O(1) interpolated brake, throttle, speed, steering and elapsed time, plus `forward_time` across the line) and `compare_laps` with per-turn windows that wrap across the line and report feet-and-hands diffs. |
| `src/beeps.rs` | Five warm 16-bit mono WAVs synthesized in RAM (soft attack, raised-cosine release). Plays them with `PlaySoundW(SND_MEMORY \| SND_ASYNC)` and calls `timeBeginPeriod(1)`. The metronome scheduler starts the countdown from the reference elapsed-time table and spaces beats using the telemetry clock, handles start/finish wrap-around, skips stale steps and fires a late final cue if a tick is missed. |
| `src/overlay.rs` | The eframe/egui (glow) overlay: solid surface, Win32 `WS_EX_LAYERED`/`WS_EX_TRANSPARENT`/`HWND_TOPMOST` styling, pedal and steering traces. |
| `src/nim.rs` | NVIDIA NIM chat completions on a background thread, the feet-and-hands local fallback, the radio-rule filter, the delivery gate (incl. the 4.5 s cue quiet zone) and Windows TTS. |
| `src/app.rs`, `src/supervisor.rs` | The main window. The supervisor probes the iRacing header every 2 s and runs `--live` as a child process while the sim is connected (stopped 20 s after it disconnects, not restarted after the overlay is closed until iRacing restarts). |
| `src/update.rs` | Reads the latest release's `latest.json` from GitHub's download CDN (no API rate limit), or the GitHub API if that fails. Offers only a newer stable release with a SHA-256, verifies size and digest after download and swaps the exe. The next start deletes the old one. `src/app.rs` checks at start and every 30 min, and after a failed check in 30 s, 2 min, 10 min, then every 30 min. |
| `src/storage.rs` | Finds `Documents\iRacing Coach` and moves the files of versions before 0.19.2 there. |
| `src/debrief/` | The debrief: `.ibt` parser, lap segmentation and corner analysis, Garage 61 token check and lap import, the debrief UI. |
| `src/engine.rs` | The 60 Hz loop shared by live and replay modes. On each tick it plays any due cue first, then updates lap recording, delta and radio, then publishes `LiveState`. Closing the overlay sets a shared shutdown flag; the worker stops within ~50 ms and is joined before exit. |

## Build

Requires Rust 1.88 or newer (the crate's `rust-version`).

```powershell
cargo test
cargo build --release      # target\release\iracing-coach.exe
```

CI (`.github/workflows/build-windows.yml`) runs both commands on `windows-latest` and uploads the exe.

To release: bump `version` in `Cargo.toml`, merge, then push a matching tag (`git tag v0.3.1 && git push origin v0.3.1`). `.github/workflows/release.yml` builds the exe and attaches it and `latest.json` to that release, which makes the update button appear in installed copies.
