on run argv
    set cmd to "/usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin /bin/sh -c"
    repeat with arg in argv
        set cmd to cmd & " " & quoted form of (arg as text)
    end repeat
    do shell script cmd with administrator privileges
end run
