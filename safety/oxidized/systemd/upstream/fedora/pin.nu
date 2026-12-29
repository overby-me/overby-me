#!/usr/bin/env nu
# pin.nu: looks up the packages of ./packages.nuon in Fedora's repository, with all that they depend on, and writes ./packages.json.
#
#     nix shell nixpkgs#{dnf5,createrepo_c,zstd,curl} -c nu pin.nu

const HERE = path self .

# The releases of Fedora do not change once they are out. Updates are left alone, since old ones disappear from the mirrors.
def main [] {
    let wanted = (open $"($HERE)/packages.nuon")
    let fedora = $"https://dl.fedoraproject.org/pub/fedora/linux/releases/($wanted.release)/Everything/x86_64/os"
    let koji = $"https://kojipkgs.fedoraproject.org/packages/systemd/($wanted.systemd.version)/($wanted.systemd.release)"
    let work = (mktemp --directory --tmpdir)
    mkdir $"($work)/koji" $"($work)/repos" $"($work)/empty"

    # The packages of the build that are not for debugging, signed as they were in the distribution.
    let systemd = ([x86_64 noarch] | each {|arch|
        http get $"($koji)/($arch)/" | parse --regex 'href="(?<file>systemd-[^"]+[.]rpm)"' | get file
            | where $it !~ '-(debuginfo|debugsource)-' | each {|file| {file: $file, url: $"($koji)/data/signed/($wanted.systemd.key)/($arch)/($file)"} }
    } | flatten)
    for p in $systemd { http get --raw $p.url | save $"($work)/koji/($p.file)" }
    ^createrepo_c --quiet $"($work)/koji"

    # In the repository these are newer.
    let names = ($systemd.file | each {|f| $f | split row $"-($wanted.systemd.version)-" | first } | append [systemd-boot systemd-imds systemd-import-keys systemd-standalone-report])
    [
        "[fedora]" "name=fedora" $"baseurl=($fedora)" "gpgcheck=0" $"excludepkgs=($names | str join ','),*.i686"
        "[koji]" "name=koji" $"baseurl=file://($work)/koji" "gpgcheck=0" ""
    ] | str join "\n" | save $"($work)/repos/all.repo"

    let dnf = [
        $"--installroot=($work)/root" "--use-host-config" $"--setopt=reposdir=($work)/repos" $"--setopt=varsdir=($work)/empty"
        $"--setopt=pluginpath=($work)/empty" $"--setopt=cachedir=($work)/cache" $"--setopt=persistdir=($work)/persist"
        $"--setopt=logdir=($work)/log" "--setopt=install_weak_deps=0" "--setopt=metadata_expire=never" $"--releasever=($wanted.release)"
    ]

    # mkosi/mkosi.conf.d/centos-fedora/systemd.prepare: what our packages recommend and suggest, too. They are not there yet, but
    # Fedora's of the same version and those of the older one name it.
    let weak = ([recommends suggests] | each {|kind|
        ^dnf5 ...$dnf --quiet "--setopt=disable_excludes=*" repoquery --arch=x86_64,noarch $"--($kind)" ...($names | where $it !~ standalone) | lines
    } | flatten | uniq | where $it !~ 'systemd|libcurl-minimal|grubby|sdubby')

    let urls = ($wanted.sets | update main {|s| $s.main ++ $weak } | items {|name, packages|
        # `dnf5 download --resolve` leaves out what is needed on a condition only, as in "Requires: (a if b)".
        let all = (do { ^dnf5 ...$dnf install --assumeno ...$packages } | complete)
        let nevras = ($all.stdout | parse --regex '(?m)^ (?<name>\S+) +(?<arch>x86_64|noarch) +(?:\d+:)?(?<evr>\S+) ' | each {|p| $"($p.name)-($p.evr).($p.arch)" })
        if ($nevras | is-empty) { error make {msg: $"($name): ($all.stdout)($all.stderr)"} }
        let urls = (^dnf5 ...$dnf download --url ...$nevras | lines | where $it =~ '^(https|file)://')
        print $"($name): ($urls | length) packages"
        if ($urls | length) != ($nevras | length) { error make {msg: $"dnf5 names ($nevras | length)"} }
        $urls
    } | flatten | uniq | where $it starts-with "https:" | sort)

    let primary = (http get --raw $"($fedora)/repodata/repomd.xml" | decode utf-8 | parse --regex 'href="(?<f>repodata/[0-9a-f]+-primary[.]xml[.]zst)"' | get 0.f)
    let checksums = (http get --raw $"($fedora)/($primary)" | ^zstd -dc
        | ^grep -oE 'pkgid="YES">[0-9a-f]{64}|<location href="[^"]+"' | lines | chunks 2
        | each {|l| {path: ($l.1 | str replace '<location href="' '' | str trim --right --char '"'), sha256: ($l.0 | str substring 12..)} })
    let packages = ($urls | each {|url| {url: $url, path: ($url | str replace $"($fedora)/" "")} } | join $checksums path)
    if ($packages | length) != ($urls | length) { error make {msg: "a package without a checksum"} }

    {
        release: $wanted.release
        tools: $wanted.sets.tools
        packages: ($packages | reduce --fold {} {|p, all| $all | insert $"linux/releases/($wanted.release)/Everything/x86_64/os/($p.path)" $p.sha256 })
        systemd: ($systemd | sort-by url | reduce --fold {} {|p, all| $all | insert $p.url (open --raw $"($work)/koji/($p.file)" | hash sha256) })
    } | to json --tabs 1 | save --force $"($HERE)/packages.json"
    rm --recursive $work
}
