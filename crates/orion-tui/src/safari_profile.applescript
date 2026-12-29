-- Open a link in one of Safari's profiles: `osascript -e <this> -- <profile> <url>`.
--
-- Safari has no flag and no scripting term for a profile, but with more than
-- one profile every window's title starts with its own: "Work — Page title".
-- The frontmost window of the profile takes the link in a new tab. With none
-- open, File > New Window > New <profile> Window makes one (macOS 15 on),
-- which is System Events pressing a menu and so needs macOS's ACCESSIBILITY
-- permission.
--
-- Windows are held by id: raising one renumbers the rest.
--
-- Two errors are its own, which `safari_profile.rs` explains to the user:
--   9001  Safari has no such profile
--   9002  no window open in it, and no permission to open one

on windowOf(prof)
	tell application "Safari" to set {ids, titles} to {id, name} of windows
	repeat with i from 1 to count of ids
		set title to item i of titles
		if title is not missing value and title starts with (prof & " — ") then
			-- A closed window can stay listed, with no tabs.
			tell application "Safari" to set tabCount to count of tabs of window id (item i of ids)
			if tabCount > 0 then return item i of ids
		end if
	end repeat
	return missing value
end windowOf

on waitForWindow(prof, secs)
	repeat secs * 10 times
		set found to my windowOf(prof)
		if found is not missing value then return found
		delay 0.1
	end repeat
	return missing value
end waitForWindow

-- Whether `prof` is in `label` as a whole name: "Work" in "New Work Window",
-- not in "New Homework Window".
on names(label, prof)
	set letters to "abcdefghijklmnopqrstuvwxyz0123456789"
	set start to offset of prof in label
	if start is 0 then return false
	set finish to start + (length of prof)
	if start > 1 and letters contains (character (start - 1) of label) then return false
	if finish ≤ (length of label) and letters contains (character finish of label) then return false
	return true
end names

-- Which of a menu's `labels` is for `prof`, or 0. In English that is "New Work
-- Window" and nothing near it. In another language it is the shortest that
-- names it, as "Work" is also in the item for "Work 2".
on itemFor(prof, labels)
	set best to 0
	set inEnglish to false
	repeat with i from 1 to count of labels
		set label to item i of labels
		if label is ("New " & prof & " Window") then return i
		if label starts with "New " and label ends with " Window" then set inEnglish to true
	end repeat
	if inEnglish then return 0
	repeat with i from 1 to count of labels
		set label to item i of labels
		if label is not missing value and my names(label, prof) then
			if best is 0 or (length of label) < (length of (item best of labels)) then set best to i
		end if
	end repeat
	return best
end itemFor

-- The File menu is the third (Apple, Safari, File) and New Window its first
-- item, whatever the language.
on pressNewWindow(prof)
	tell application "System Events"
		if not (UI elements enabled) then error "no Accessibility permission" number 9002
		tell process "Safari"
			set newWindow to menu item 1 of menu 1 of menu bar item 3 of menu bar 1
			if not (exists menu 1 of newWindow) then error "no such profile" number 9001
			set found to my itemFor(prof, name of menu items of menu 1 of newWindow)
			if found is 0 then error "no such profile" number 9001
			click menu item found of menu 1 of newWindow
		end tell
	end tell
end pressNewWindow

on run argv
	set {prof, link} to argv
	with timeout of 60 seconds
		if application "Safari" is running then
			set target to my windowOf(prof)
		else
			-- It may bring back the windows it was quit with.
			tell application "Safari" to activate
			set target to my waitForWindow(prof, 3)
		end if
		if target is missing value then
			my pressNewWindow(prof)
			set target to my waitForWindow(prof, 5)
			if target is missing value then error "no window titled for the profile came"
			tell application "Safari" to set URL of current tab of window id target to link
		else
			tell application "Safari" to tell window id target
				set current tab to (make new tab at end of tabs with properties {URL:link})
			end tell
		end if
		-- The link is open: a window that won't come forward is no failure,
		-- which would open it a second time.
		try
			tell application "Safari"
				if miniaturized of window id target then set miniaturized of window id target to false
				set index of window id target to 1
				activate
			end tell
		end try
	end timeout
end run
