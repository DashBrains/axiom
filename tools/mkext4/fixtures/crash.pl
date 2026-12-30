#!/usr/bin/perl
# Runs e2fsck on the disks that the crash tests of the ext4 writer left in this
# directory, and writes what became of them back. Each NAME.disks has one line
# for a disk: a task, the form of its orphans ("list", or "file:N" with the inode
# of the orphan file), what waits once the journal is replayed, then SECTOR:PLACE
# for each sector that differs from NAME.base. PLACE counts the sectors of
# NAME.pool. What waits is
#   gone=N:USER:GROUP:MODE:SIZE:NEXT,...  inodes without a name
#   cut=N:SIZE:NEXT,...    inodes with a name; SIZE covers also the blocks behind
#                          the end
#   blocks=B,...           blocks that only inodes without a name have
#   attributes=B:C:L,...   attribute blocks that they share, with the count of
#                          users and the users with a name
#   directories=G:C:L,...  the same for the directories in a group
#   large=N,...            directories of three blocks or more without an index,
#                          apart from lost+found
# NEXT is the deletion time. A list keeps the next inode there.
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
my $rebuilds = qr/^Pass 3A: Optimizing directories$/;
my $modified = qr/^\S+: \*{5} FILE SYSTEM WAS MODIFIED \*{5}$/;

# These follow on a volume with an orphan file, whose inode this is. All entries
# of the tests lie in its first block. The status is 1 then.
sub cleared {
    my ($file, $some) = @_;
    my $what = $some
        ? qr/^Orphan file \(inode $file\) block 0 is not clean\.$/
        : qr/^Feature orphan_present is set but orphan file is clean\.$/;
    return ($what, qr/^Clear\? yes$/, $modified);
}

# Numbers as a check prints those that are missing: " -5 -(7--9)".
sub ranges {
    my $text = '';
    while (@_) {
        my $first = my $last = shift;
        $last = shift while @_ && $_[0] == $last + 1;
        $text .= $first == $last ? " -$first" : " -($first--$last)";
    }
    return $text;
}

# What a check without a repair says about files that wait, by its cause. Their
# blocks and inodes are still marked as used, but nothing leads to them.
sub complaints {
    my ($form, $waits) = @_;
    my @gone = map { [split /:/] } @{$waits->{gone}};
    my @cut  = map { [split /:/] } @{$waits->{cut}};
    my @lines;
    if ($form eq 'list') {
        # A deletion time that is an inode number looks like a list.
        my @listed = map { $_->[0] } grep { $_->[-1] } @gone, @cut;
        push @lines, 'Inodes that were part of a corrupted orphan linked list found.' if @listed;
        push @lines, map { "Inode $_ was part of the orphaned inode list.  IGNORED." } @listed;
    }
    push @lines, map { "Deleted inode $_->[0] has zero dtime." } grep { !$_->[-1] } @gone;
    push @lines, map { "Inode $_->[0] is in use, but has dtime set." } grep { $_->[-1] } @cut;
    push @lines, 'Block bitmap differences: ' . ranges(sort { $a <=> $b } @{$waits->{blocks}})
        if @{$waits->{blocks}};
    push @lines, 'Inode bitmap differences: ' . ranges(sort { $a <=> $b } map { $_->[0] } @gone)
        if @gone;
    for (@{$waits->{attributes}}) {
        my ($block, $count, $left) = split /:/;
        push @lines, "Extended attribute block $block has reference count $count, should be $left.";
    }
    for (@{$waits->{directories}}) {
        my ($group, $count, $left) = split /:/;
        push @lines, "Directories count wrong for group #$group ($count, counted=$left).";
    }
    return @lines;
}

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
    my %gone = map {
        my ($inode, $user, $group, $mode, $size) = split /:/;
        my $about = sprintf 'uid=%d, gid=%d, mode=0%o, size=%d', $user, $group, $mode, $size;
        ("Clearing orphaned inode $inode ($about)" => 1);
    } @{$waits->{gone}};
    my $some = %gone;
    @other = grep { !delete $gone{$_} } @other;
    die "e2fsck -fy left orphans for $task:\n$text" if %gone;
    # A repair rebuilds each large directory, with an index if it needs one.
    my @rebuilds = @{$waits->{large}} ? ($rebuilds) : ();

    for my $case (@{$cases{$task}}) {
        my ($exit, @wanted) = @$case;
        push @wanted, @rebuilds;
        return if !$some && !@rebuilds && $status == $exit && same_lines(\@other, \@wanted);
        return
            if ($some ? $orphans eq 'list' : @rebuilds)
            && $status == $exit
            && same_lines(\@other, [@wanted, $modified]);
        return
            if $orphans =~ /^file:(\d+)$/
            && $status == 1
            && same_lines(\@other, [@wanted, cleared($1, $some)]);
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
    my %expected = map { $_ => 1 } complaints($orphans, $waits);
    @other = grep { !delete $expected{$_} } @other;
    die "e2fsck -fn does not name what waits for $task:\n", (map { "$_\n" } keys %expected), "\n$text"
        if %expected;

    my @wanted;
    push @wanted,
        qr/^Orphan file \(inode $1\) block 0 is not clean\.$/,
        qr/^Clear\? no$/,
        qr/^Failed to initialize orphan file\.$/,
        qr/^Recreate\? no$/
        if $orphans =~ /^file:(\d+)$/;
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
        my %waits = map { $_ => [] } qw(gone cut blocks attributes directories large);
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
