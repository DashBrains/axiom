#!/usr/bin/perl
# Runs e2fsck on the disks that the crash tests of the ext4 writer left in this
# directory, and writes what became of them back. Each NAME.disks has one line
# for a disk: a task, the form of its orphans ("list" or "file"), the inodes that
# wait once the journal is replayed, then SECTOR:PLACE for each sector that
# differs from NAME.base. PLACE counts the sectors of NAME.pool. The inodes are
#   gone=N,N        without a name, still to be removed
#   cut=N:SIZE,...  with a name, and blocks behind the end; SIZE covers them all
use strict;
use warnings;

my $sector = 512;
my $chunk  = 4096;

# Lines that e2fsck prints for a sound volume.
my @plain = (
    qr/^e2fsck \d/,
    qr/^\S+: recovering journal$/,
    qr/^Pass [1-5]: Checking /,
    qr/^\S+: \d+\/\d+ files \(\d+\.\d% non-contiguous\), \d+\/\d+ blocks$/,
);

# What else a repair says for a task, with its status. All lines of one case must
# be there, once and in this order.
my $bad_checksum = qr/^Journal checksum error found in \S+$/;
my $not_replayed = qr/^Journal transaction \d+ was corrupt, replay was aborted\.$/;
my %cases = (
    Raw        => [[0]],
    TornCommit => [[0, $not_replayed]],
    Recovered  => [],
    OldCommit  => [[1, $bad_checksum]],
    Replayed   => [],
);
my $modified = qr/^\S+: \*{5} FILE SYSTEM WAS MODIFIED \*{5}$/;
# These follow on a volume with an orphan file. The status is 1 then.
my @orphan_file = (
    qr/^Feature orphan_present is set but orphan file is clean\.$/,
    qr/^Clear\? yes$/,
    $modified,
);
# The same if entries are left.
my @orphan_entries = (
    qr/^Orphan file \(inode \d+\) block 0 is not clean\.$/,
    qr/^Clear\? yes$/,
    $modified,
);
# What a check says about files that wait to be removed. Their blocks are still
# marked as used, but nothing leads to them.
my $listed      = qr/(?: -(?:\d+|\(\d+--\d+\)))+/;
my @differences = (
    qr/^Extended attribute block \d+ has reference count \d+, should be \d+\.$/,
    qr/^Block bitmap differences: $listed$/,
    qr/^Inode bitmap differences: $listed$/,
    qr/^Directories count wrong for group #\d+ \(\d+, counted=\d+\)\.$/,
);

sub slurp {
    my ($path) = @_;
    open my $file, '<:raw', $path or die "$path: $!\n";
    local $/ = undef;
    return scalar <$file>;
}

sub same_lines {
    my ($lines, $wanted) = @_;
    return 0 unless @$lines == @$wanted;
    for my $index (0 .. $#$lines) {
        return 0 unless $lines->[$index] =~ $wanted->[$index];
    }
    return 1;
}

sub repair {
    my ($image, $task, $orphans, $waits) = @_;
    my ($status, $text, @other) = e2fsck('-fy', $image);

    # Each file without a name is removed, in any order.
    my %gone = map { $_ => 1 } @{$waits->{gone}};
    my $some = %gone;
    @other = grep { !(/^Clearing orphaned inode (\d+) \(.*\)$/ && delete $gone{$1}) } @other;
    die "e2fsck -fy left orphans for $task:\n$text" if %gone;

    for my $case (@{$cases{$task}}) {
        my ($exit, @wanted) = @$case;
        return if !$some && $status == $exit && same_lines(\@other, \@wanted);
        return
            if $some
            && $orphans eq 'list'
            && $status == $exit
            && same_lines(\@other, [@wanted, $modified]);
        return
            if $orphans eq 'file'
            && $status == 1
            && same_lines(\@other, [@wanted, $some ? @orphan_entries : @orphan_file]);
    }
    die "e2fsck -fy gave status $status for $task:\n$text";
}

# e2fsck 1.47.0 damages a tree with several nodes when it shortens the file of
# such an orphan, also on a volume that mke2fs and debugfs made. So debugfs
# replays the journal. It also takes the end of a tree from the size of the file,
# so a copy gets sizes that cover all blocks. Then the files must be sound.
sub replay {
    my ($image, $task, $orphans, $waits) = @_;
    # A bitmap can be new and its checksum still in the journal.
    debugfs($image, '-n', 'journal_run');
    my $copy = "$image.copy";
    open my $file, '>:raw', $copy or die "$copy: $!\n";
    print {$file} slurp($image) or die "$copy: $!\n";
    close $file or die "$copy: $!\n";
    debugfs($copy, map { my ($inode, $size) = split /:/; "sif <$inode> size $size" } @{$waits->{cut}});
    my ($status, $text, @other) = e2fsck('-fn', $copy);
    unlink $copy or die "$copy: $!\n";
    my $clean = !@other;

    s/  Fix\? no$// for @other;
    @other = grep { $_ ne 'Fix? no' } @other;
    # A list goes through the time of deletion of each inode. The last inode has
    # none, and no inode of an orphan file has one.
    my $in_list = qr/was part of the orphaned inode list\.  IGNORED\.$/;
    my @waiting = (
        qr/^Inodes that were part of a corrupted orphan linked list found\.$/,
        map({ qr/^Inode $_ $in_list/, qr/^Deleted inode $_ has zero dtime\.$/ } @{$waits->{gone}}),
        map({ my ($inode) = split /:/; qr/^Inode $inode $in_list/, qr/^Inode $inode is in use, but has dtime set\.$/ }
            @{$waits->{cut}}),
    );
    for my $line (@waiting, @{$waits->{gone}} ? @differences : ()) {
        @other = grep { !/$line/ } @other;
    }

    my @wanted;
    push @wanted,
        qr/^Orphan file \(inode \d+\) block 0 is not clean\.$/,
        qr/^Clear\? no$/,
        qr/^Failed to initialize orphan file\.$/,
        qr/^Recreate\? no$/
        if $orphans eq 'file';
    push @wanted, qr/^\S+: \*{10} WARNING: Filesystem still has errors \*{10}$/ if !$clean;
    return if $status == ($clean ? 0 : 4) && same_lines(\@other, \@wanted);
    die "e2fsck -fn gave status $status after a replay for $task:\n$text";
}

# Runs the requests. debugfs prints one line of its own, and an error in more.
sub debugfs {
    my ($image, @requests) = @_;
    my @options = @requests && $requests[0] =~ /^-/ ? shift @requests : ();
    for my $request (@requests) {
        my $said = qx(debugfs @options -w -R '$request' $image 2>&1);
        die "debugfs $request gave status $?:\n$said" if $? || $said !~ /\Adebugfs \d[^\n]*\n\z/;
    }
    return;
}

sub check {
    my ($image, $task) = @_;
    my ($status, $text, @other) = e2fsck('-fn', $image);
    die "e2fsck -fn gave status $status for $task:\n$text" if $status || @other;
    return;
}

# Returns the status, the text, and the lines that need a reason.
sub e2fsck {
    my ($mode, $image) = @_;
    # Trees with room to spare are sound, and not what this looks for.
    my $text = qx(e2fsck -E no_optimize_extents $mode $image 2>&1);
    die "a signal ended e2fsck\n" if $? & 127;
    my @other = grep {
        my $line = $_;
        $line ne '' && !grep { $line =~ $_ } @plain;
    } split /\n/, $text;
    return ($? >> 8, $text, @other);
}

sub run {
    my ($name, $image) = @_;
    my $base  = slurp("$name.base");
    my $pool  = slurp("$name.pool");
    my %place;
    my $places = length($pool) / $sector;
    open my $lines, '<', "$name.disks" or die "$name.disks: $!\n";
    open my $done, '>', "$name.done" or die "$name.done: $!\n";
    open my $more, '>>:raw', "$name.pool" or die "$name.pool: $!\n";
    open my $disk, '+>:raw', $image or die "$image: $!\n";
    syswrite($disk, $base) == length $base or die "$image: $!\n";

    my $count = 0;
    while (my $line = <$lines>) {
        $count++;
        my ($task, $orphans, @sectors) = split ' ', $line;
        exists $cases{$task} or die "$name, disk $count: unknown task $task\n";
        my %waits = (gone => [], cut => []);
        while (@sectors && $sectors[0] =~ /^(\w+)=([\d:,]+)$/) {
            exists $waits{$1} or die "$name, disk $count: unknown field $1\n";
            $waits{$1} = [split /,/, $2];
            shift @sectors;
        }
        for (@sectors) {
            my ($at, $from) = split /:/;
            sysseek $disk, $at * $sector, 0 or die "$image: $!\n";
            syswrite($disk, substr $pool, $from * $sector, $sector) == $sector
                or die "$image: $!\n";
        }

        eval {
            if ($task eq 'Replayed') {
                replay($image, $task, $orphans, \%waits);
            }
            else {
                repair($image, $task, $orphans, \%waits) if $task ne 'Recovered';
                check($image, $task);
            }
            1;
        } or die "$name, disk $count: $@";

        my $after = slurp($image);
        length $after == length $base or die "$name, disk $count: another size\n";
        my @changed;
        for (my $at = 0; $at < length $base; $at += $chunk) {
            next if substr($after, $at, $chunk) eq substr($base, $at, $chunk);
            for (my $part = $at; $part < $at + $chunk; $part += $sector) {
                my $bytes = substr $after, $part, $sector;
                next if $bytes eq substr $base, $part, $sector;
                if (!exists $place{$bytes}) {
                    $place{$bytes} = $places++;
                    print {$more} $bytes or die "$name.pool: $!\n";
                }
                push @changed, $part / $sector . ":$place{$bytes}";
            }
            sysseek $disk, $at, 0 or die "$image: $!\n";
            syswrite($disk, substr $base, $at, $chunk) == $chunk
                or die "$image: $!\n";
        }
        print {$done} "@changed\n" or die "$name.done: $!\n";
    }
    close $done or die "$name.done: $!\n";
    close $more or die "$name.pool: $!\n";
    close $disk or die "$image: $!\n";
    print "$name: e2fsck accepts $count disks\n";
    return;
}

my %running;
for my $disks (glob '*.disks') {
    (my $name = $disks) =~ s/\.disks$//;
    my $child = fork // die "fork: $!\n";
    if (!$child) {
        # Two runs of e2fsck for each disk are much faster in memory.
        my $image = (-d '/dev/shm' ? '/dev/shm' : '.') . "/axiom-$$-$name.img";
        my $done  = eval { run($name, $image); 1 } or print STDERR $@;
        unlink $image or !-e $image or die "$image: $!\n";
        exit($done ? 0 : 1);
    }
    $running{$child} = $name;
}
die "no disks\n" unless %running;
my $failed = 0;
while ((my $child = wait) > 0) {
    $failed = 1 if $?;
}
exit $failed;
