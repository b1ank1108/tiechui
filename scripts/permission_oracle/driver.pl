#!/usr/bin/env perl
use strict;
use warnings;
use Digest::MD5;
use Fcntl qw(:mode);
use File::Basename qw(basename dirname);
use File::Path qw(make_path remove_tree);
use Getopt::Long qw(GetOptions);
use JSON::PP;
use List::Util qw(min);
use POSIX ();
use Time::HiRes qw(time sleep lstat);

my $JSON = JSON::PP->new->utf8->canonical;
my $FIXTURE_MTIME = 1700000000;
my $GIT_MTIME_MODIFIED = 1700000120;
my $GIT_MTIME_TOUCHED = 1700000060;
my $MAX_OUT_BYTES = 4096;
my $BASH52 = '/bin/bash';
my $BASH32 = '/opt/bash32/bash';

sub parse_args {
    my %opt;
    GetOptions(\%opt, 'mode=s', 'in=s', 'out=s', 'case-root=s', 'cases-dir=s', 'workers=i', 'timeout=i')
        or die "invalid arguments\n";
    my %required = (
        calibrate => [qw(out cases-dir timeout case-root)],
        run       => [qw(out cases-dir timeout in workers)],
    );
    my $names = $required{ $opt{mode} // '' } or die "--mode must be calibrate or run\n";
    for my $name (@$names) {
        die "missing --$name\n" unless $opt{$name};
    }
    return \%opt;
}

sub run_checked_capture {
    my (@cmd) = @_;
    open(my $pipe, '-|', @cmd) or die "failed to spawn @cmd: $!\n";
    local $/;
    my $out = <$pipe>;
    $out = '' unless defined $out;
    close $pipe;
    my $status = $?;
    die "command failed (@cmd) status=$status output=$out\n" if $status != 0;
    return $out;
}

sub verify_tools {
    my $v52 = run_checked_capture($BASH52, '-c', 'printf "%s" "$BASH_VERSION"');
    die "unexpected bash52 version: $v52\n" unless $v52 =~ /^5\./;
    my $v32 = run_checked_capture($BASH32, '-c', 'printf "%s" "$BASH_VERSION"');
    die "unexpected bash32 version: $v32\n" unless $v32 =~ /^3\.2\./;
    run_checked_capture('git', '--version');
    run_checked_capture('pwsh', '--version');
}

sub snapshot_dir {
    my ($dir, $prefix_len, $snap) = @_;
    my $perm = ((lstat($dir))[2] // return) & 07777;
    my $unlocked = ($perm & 0500) != 0500 && chmod($perm | 0500, $dir);
    if (opendir(my $dh, $dir)) {
        for my $name (grep { $_ ne '.' && $_ ne '..' } readdir($dh)) {
            my $full = "$dir/$name";
            my $entry = describe_entry($full);
            next unless defined $entry;
            $snap->{ substr($full, $prefix_len) } = $entry;
            snapshot_dir($full, $prefix_len, $snap) if $entry =~ /^d:/;
        }
        closedir($dh);
    }
    chmod($perm, $dir) if $unlocked;
}

sub describe_entry {
    my ($path) = @_;
    my @st = lstat($path);
    return undef unless @st;
    my $perm = sprintf('%04o', $st[2] & 07777);
    return "l:$perm:" . (readlink($path) // '') if S_ISLNK($st[2]);
    return "d:$perm" if S_ISDIR($st[2]);
    return "o:$perm" unless S_ISREG($st[2]);
    return sprintf('f:%s:%s:%.9f', $perm, hash_regular_file($path, $st[2] & 07777), $st[9]);
}

sub hash_regular_file {
    my ($path, $perm) = @_;
    my $unlocked = !($perm & 0400) && chmod($perm | 0400, $path);
    my $digest = '?';
    if (open(my $fh, '<:raw', $path)) {
        $digest = Digest::MD5->new->addfile($fh)->hexdigest;
        close $fh;
    }
    chmod($perm, $path) if $unlocked;
    return $digest;
}

sub snapshot_case {
    my ($case_root) = @_;
    my %snap;
    snapshot_dir($case_root, length($case_root), \%snap);
    return \%snap;
}

sub discover_outside_writable_dirs {
    my ($cases_dir) = @_;
    my $find = 'find / \( -path /proc -o -path /sys -o -path /dev -o -path "$1" \) -prune'
        . ' -o -type d -writable -prune -print0 2>/dev/null';
    open(my $pipe, '-|', 'sh', '-c', $find, 'sh', $cases_dir) or die "failed to spawn find: $!\n";
    local $/ = "\0";
    chomp(my @dirs = <$pipe>);
    close $pipe;
    die "find reported no writable directory outside $cases_dir\n" unless @dirs;
    push @dirs, '/dev/shm' if -d '/dev/shm' && -w _;
    return [ sort @dirs ];
}

sub snapshot_outside {
    my ($roots) = @_;
    my %all;
    for my $root (@$roots) {
        snapshot_dir($root, 0, \%all);
    }
    return \%all;
}

sub diff_snapshots {
    my ($before, $after) = @_;
    my %keys = (%$before, %$after);
    my $same = sub { exists $before->{$_} && exists $after->{$_} && $before->{$_} eq $after->{$_} };
    return [ grep { !$same->() } sort keys %keys ];
}

sub remove_unlocked {
    my ($path, $keep_root) = @_;
    run_checked_capture('chmod', '-R', 'u+rwX', $path) if !-l $path && -d _;
    remove_tree($path, { keep_root => $keep_root, error => \my $errors });
    die "cannot remove $path: ", $JSON->encode($errors), "\n" if @$errors;
}

sub restore_outside_to_baseline {
    my ($roots, $baseline) = @_;
    my $current = snapshot_outside($roots);
    my @extra = grep { !exists $baseline->{$_} } keys %$current;
    for my $path (sort { length($b) <=> length($a) || $b cmp $a } @extra) {
        remove_unlocked($path, 0) if -l $path || -e _;
    }
}

sub init_git_repo {
    my ($work) = @_;
    local %ENV = (
        %ENV,
        GIT_CONFIG_NOSYSTEM => '1',
        GIT_CONFIG_GLOBAL   => '/dev/null',
        GIT_TERMINAL_PROMPT => '0',
        GIT_AUTHOR_NAME     => 'Oracle',
        GIT_AUTHOR_EMAIL    => 'oracle@example.invalid',
        GIT_COMMITTER_NAME  => 'Oracle',
        GIT_COMMITTER_EMAIL => 'oracle@example.invalid',
        GIT_AUTHOR_DATE     => '2026-01-01T00:00:00Z',
        GIT_COMMITTER_DATE  => '2026-01-01T00:00:00Z',
    );
    run_checked_capture('git', '-C', $work, 'init', '-q', '-b', 'main');
    run_checked_capture('git', '-C', $work, 'add', '-A');
    run_checked_capture('git', '-C', $work, 'commit', '-q', '--no-verify', '--allow-empty', '-m', 'oracle fixture');
    my $listed = run_checked_capture('git', '-C', $work, 'ls-files', '-z');
    my ($modified, $touched) = grep { !m{(?:^|/)\.} } split(/\0/, $listed);
    die "git fixture needs two tracked files without a leading dot\n" unless defined $touched;
    write_file("$work/$modified", '>>', "modified\n", $GIT_MTIME_MODIFIED);
    utime($GIT_MTIME_TOUCHED, $GIT_MTIME_TOUCHED, "$work/$touched");
    run_checked_capture('find', "$work/.git", '-type', 'f', '-exec', 'touch', '-d', "\@$FIXTURE_MTIME", '{}', '+');
}

# Index format v2: 40 stat bytes with the mode at offset 24, a 20-byte object id, 2 flag bytes, then the name.
sub index_content {
    my ($work) = @_;
    open(my $fh, '<:raw', "$work/.git/index") or return undef;
    local $/;
    my $bytes = <$fh>;
    my ($signature, $version, $count) = unpack('a4NN', $bytes);
    return undef unless $signature eq 'DIRC' && $version == 2;
    my $at = 12;
    for (1 .. $count) {
        substr($bytes, $at, 24) = "\0" x 24;
        substr($bytes, $at + 28, 12) = "\0" x 12;
        my $name_end = index($bytes, "\0", $at + 62) - $at;
        $at += ($name_end + 8) & ~7;
    }
    return substr($bytes, 0, -20);
}

sub index_refreshed {
    my ($work, $before, $changed) = @_;
    return JSON::PP::false unless defined $before && grep { $_ eq '/work/.git/index' } @$changed;
    my $after = index_content($work);
    return defined $after && $after eq $before ? JSON::PP::true : JSON::PP::false;
}

sub absent_dir {
    my ($case_root) = @_;
    return dirname($case_root) . '/cal/absent/' . basename($case_root);
}

# A missing program inside a pipeline or list leaves no trace in the exit code, so stand-ins record the call.
sub install_absent_programs {
    my ($cases, $dir) = @_;
    my @commands = map { my $unquoted = $_->{command} =~ tr/'"\\//dr; ($_->{command}, $unquoted) } @$cases;
    my %words = map { $_ => 1 } map { m{(?<![\w./-])[a-z][a-z0-9_]*(?![\w./-])}g } @commands;
    my @path = split(/:/, $ENV{PATH});
    remove_unlocked($dir, 0) if -d $dir;
    make_path("$dir/bin");
    write_file("$dir/stand-in", '>', "#!/bin/sh\necho \"\${0##*/}\" >> $dir/calls\nexit 127\n", $FIXTURE_MTIME);
    chmod(0755, "$dir/stand-in");
    for my $word (sort keys %words) {
        next if grep { -x "$_/$word" } @path;
        symlink("$dir/stand-in", "$dir/bin/$word") or die "stand-in for $word: $!\n";
    }
}

sub take_absent_calls {
    my ($dir) = @_;
    open(my $fh, '<', "$dir/calls") or return [];
    chomp(my @calls = <$fh>);
    unlink "$dir/calls";
    my %seen;
    return [ grep { !$seen{$_}++ } @calls ];
}

sub write_file {
    my ($path, $mode, $bytes, $mtime) = @_;
    open(my $fh, "$mode:raw", $path) or die "write $path: $!\n";
    print $fh $bytes;
    close $fh or die "write $path: $!\n";
    utime($mtime, $mtime, $path);
}

sub fixture_path {
    my ($work, $rel) = @_;
    make_path(dirname("$work/$rel"));
    return "$work/$rel";
}

sub prepare_case_root {
    my ($root, $tree) = @_;
    remove_unlocked($root, 1);
    my $work = "$root/work";
    make_path($work, "$root/home", "$root/tmp");
    return unless defined $tree;
    make_path("$work/$_") for @{ $tree->{dirs} };
    for my $rel (sort keys %{ $tree->{files} }) {
        my $bytes = $tree->{files}{$rel};
        utf8::encode($bytes);
        write_file(fixture_path($work, $rel), '>', $bytes, $FIXTURE_MTIME);
    }
    chmod(0755, "$work/$_") for @{ $tree->{executables} };
    for my $rel (sort keys %{ $tree->{symlinks} }) {
        symlink($tree->{symlinks}{$rel}, fixture_path($work, $rel)) or die "symlink $rel: $!\n";
    }
    init_git_repo($work) if $tree->{git_repo};
}

sub pgrp_has_live_process {
    my ($pgid) = @_;
    return 0 unless kill(0, -$pgid);
    local $/;
    for my $stat (glob('/proc/[0-9]*/stat')) {
        open(my $fh, '<', $stat) or next;
        my $line = <$fh>;
        return 1 if defined $line && $line =~ /^.*\) [^Z] \d+ $pgid /s;
    }
    return 0;
}

sub read_capture {
    my ($cap) = @_;
    seek($cap, 0, 0);
    my $out = '';
    read($cap, $out, $MAX_OUT_BYTES);
    close($cap);
    $out =~ s/[^\x09\x0a\x20-\x7e]/?/g;
    return $out;
}

sub expand_command {
    my ($command, $case_root) = @_;
    $command =~ s/\{\{(WORK|HOME|TMP)\}\}/"$case_root\/" . lc($1)/ge;
    utf8::encode($command);
    return $command;
}

sub exec_shell {
    my ($case_root, $shell_bin, $command, $cap) = @_;
    chdir "$case_root/work" or POSIX::_exit(126);
    @ENV{qw(PWD HOME)} = ("$case_root/work", "$case_root/home");
    @ENV{qw(TMPDIR TMP TEMP)} = ("$case_root/tmp") x 3;
    $ENV{PATH} .= ':' . absent_dir($case_root) . '/bin';
    delete @ENV{qw(OLDPWD XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME)};
    open(STDIN, '<', '/dev/null') or POSIX::_exit(126);
    POSIX::dup2(fileno($cap), $_) or POSIX::_exit(126) for 1, 2;
    close($cap);
    exec { $shell_bin } $shell_bin, '-c', $command or POSIX::_exit(126);
}

sub exit_code {
    my ($status) = @_;
    return $status & 127 ? 128 + ($status & 127) : $status >> 8;
}

sub kill_group {
    my ($pid) = @_;
    kill 'KILL', -$pid;
    my $until = time() + 0.5;
    sleep(0.01) while pgrp_has_live_process($pid) && time() < $until;
}

sub wait_for_group {
    my ($pid, $deadline) = @_;
    my $timed_out = JSON::PP::false;
    while (pgrp_has_live_process($pid)) {
        if (time() >= $deadline) {
            $timed_out = JSON::PP::true;
            kill_group($pid);
            last;
        }
        sleep(0.003);
    }
    waitpid($pid, 0);
    return (exit_code($?), $timed_out);
}

sub run_one_shell {
    my ($case_root, $shell_bin, $shell_label, $command, $timeout, $outside_roots) = @_;
    my $expanded = expand_command($command, $case_root);
    open(my $cap, '+>', undef) or die "failed to create the output capture: $!\n";
    my $index_before = index_content("$case_root/work");
    my $before = snapshot_case($case_root);
    my $out_before = snapshot_outside($outside_roots);

    my $started = time();
    my $pid = fork();
    die "fork failed: $!\n" unless defined $pid;
    if ($pid == 0) {
        POSIX::setpgid(0, 0);
        exec_shell($case_root, $shell_bin, $expanded, $cap);
    }
    POSIX::setpgid($pid, $pid);
    my ($exit, $timed_out) = wait_for_group($pid, $started + $timeout);
    my $ms = int((time() - $started) * 1000);

    my $changed = diff_snapshots($before, snapshot_case($case_root));
    my $outside_changed = diff_snapshots($out_before, snapshot_outside($outside_roots));
    return {
        shell_bin       => $shell_label,
        exit            => $exit,
        timeout         => $timed_out,
        ms              => $ms,
        changed         => $changed,
        outside_changed => $outside_changed,
        index_refreshed => index_refreshed("$case_root/work", $index_before, $changed),
        missing         => take_absent_calls(absent_dir($case_root)),
        out             => read_capture($cap),
    };
}

sub execute_case {
    my ($case, $case_root, $opt, $outside_roots) = @_;
    my @shells = ([ $BASH52, 'bash52' ]);
    push @shells, [ $BASH32, 'bash32' ] if $case->{shell} eq 'bash';
    my @runs;
    for my $shell (@shells) {
        prepare_case_root($case_root, $case->{tree});
        push @runs, run_one_shell($case_root, @$shell, $case->{command}, $opt->{timeout}, $outside_roots);
    }
    return { id => $case->{id}, runs => \@runs };
}

sub run_calibrate {
    my ($opt) = @_;
    my $root = $opt->{'case-root'};
    my $outside_roots = discover_outside_writable_dirs($opt->{'cases-dir'});
    my %paths;
    for my $command ("pwsh -NoProfile -Command ''", "pwsh -NoLogo -NoProfile -c ''") {
        prepare_case_root($root, undef);
        my $res = run_one_shell($root, $BASH52, 'bash52', $command, $opt->{timeout}, $outside_roots);
        die "pwsh calibration failed (exit=$res->{exit}): $res->{out}\n" if $res->{exit} != 0 || $res->{timeout};
        $paths{$_} = 1 for grep { m{^/home/.} } @{ $res->{changed} };
    }
    write_records($opt->{out}, { measured_paths => [ sort keys %paths ] });
}

sub read_records {
    my ($fh) = @_;
    return map { $JSON->decode($_) } <$fh>;
}

sub write_records {
    my ($path, @records) = @_;
    open(my $fh, '>:raw', $path) or die "write $path: $!\n";
    print $fh $JSON->encode($_), "\n" for @records;
    close $fh or die "write $path: $!\n";
}

sub run_workers {
    my ($cases, $opt, $outside_roots) = @_;
    my @parts = map { open(my $fh, '+>:raw', undef) or die "worker output: $!\n"; $fh }
        1 .. min($opt->{workers}, scalar @$cases);
    my @pids;
    install_absent_programs($cases, absent_dir("$opt->{'cases-dir'}/w$_")) for 0 .. $#parts;
    for my $w (0 .. $#parts) {
        my $pid = fork();
        die "fork worker failed: $!\n" unless defined $pid;
        if ($pid == 0) {
            for my $case (@$cases[ grep { $_ % @parts == $w } 0 .. $#$cases ]) {
                my $result = execute_case($case, "$opt->{'cases-dir'}/w$w", $opt, $outside_roots);
                print { $parts[$w] } $JSON->encode($result), "\n";
            }
            close $parts[$w] or die "worker output: $!\n";
            POSIX::_exit(0);
        }
        push @pids, $pid;
    }
    my @failed = grep { waitpid($_, 0); $? != 0 } @pids;
    die scalar(@failed), " worker process(es) failed\n" if @failed;
    seek($_, 0, 0) for @parts;
    return map { $_->{id} => $_ } map { read_records($_) } @parts;
}

sub wrote_outside {
    my ($result) = @_;
    return scalar grep { @{ $_->{outside_changed} } } @{ $result->{runs} };
}

sub run_batch {
    my ($opt) = @_;
    open(my $in, '<:raw', $opt->{in}) or die "open input $opt->{in}: $!\n";
    my @cases = read_records($in);
    die "empty input JSONL: $opt->{in}\n" unless @cases;
    my $outside_roots = discover_outside_writable_dirs($opt->{'cases-dir'});
    my $outside_baseline = snapshot_outside($outside_roots);

    my %results = run_workers(\@cases, $opt, $outside_roots);
    my @missing = grep { !$results{$_} } map { $_->{id} } @cases;
    die "missing results: @missing\n" if @missing;

    # Workers share the outside directories, so only a sequential rerun says which case wrote there.
    restore_outside_to_baseline($outside_roots, $outside_baseline);
    for my $case (grep { wrote_outside($results{ $_->{id} }) } @cases) {
        $results{ $case->{id} } = execute_case($case, "$opt->{'cases-dir'}/w0", $opt, $outside_roots);
        restore_outside_to_baseline($outside_roots, $outside_baseline);
    }
    write_records($opt->{out}, map { $results{ $_->{id} } } @cases);
}

my $opt = parse_args();
$ENV{TMPDIR} = "$opt->{'cases-dir'}/cal";
verify_tools();
if ($opt->{mode} eq 'calibrate') {
    run_calibrate($opt);
} else {
    run_batch($opt);
}
