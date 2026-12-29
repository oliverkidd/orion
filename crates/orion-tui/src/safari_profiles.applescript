-- Name Safari's profiles: `osascript -e <this> -- menu|titles`, one a line,
-- or "closed" when Safari isn't open, which this never opens it for.
--
--   menu    the labels of File > New Window's submenu, "New Work Window",
--           which has one per profile (macOS 15 on). It is System Events
--           reading a menu, so it needs macOS's ACCESSIBILITY permission.
--   titles  the profiles with a window open, off each window's title, which
--           is "Work — " and then its tab's once there is more than one.

on menuLabels()
	-- The File menu is the third (Apple, Safari, File) and New Window its
	-- first item, whatever the language.
	tell application "System Events" to tell process "Safari"
		set newWindow to menu item 1 of menu 1 of menu bar item 3 of menu bar 1
		if not (exists menu 1 of newWindow) then return {}
		return name of menu items of menu 1 of newWindow
	end tell
end menuLabels

on windowProfiles()
	set found to {}
	tell application "Safari" to set ids to id of windows
	repeat with i in ids
		try
			tell application "Safari" to set {title, page} to {name, name of current tab} of window id i
			set ending to " — " & page
			if title ends with ending and (length of title) > (length of ending) then
				set end of found to text 1 thru -((length of ending) + 1) of title
			end if
		end try
	end repeat
	return found
end windowProfiles

on run argv
	if application "Safari" is not running then return "closed"
	with timeout of 60 seconds
		if item 1 of argv is "menu" then
			set found to my menuLabels()
		else
			set found to my windowProfiles()
		end if
	end timeout
	set AppleScript's text item delimiters to linefeed
	return found as text
end run
