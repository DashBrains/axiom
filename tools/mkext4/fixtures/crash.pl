#!/usr/bin/perl
# Runs e2fsck on the disks that the crash tests of the ext4 writer left in this
# directory, and writes what became of them back. Each NAME.disks has one line
# for a disk: a task, the form of its orphans ("list" or "file"), then
# SECTOR:PLACE for each sector that differs from NAME.base. PLACE counts the
# sectors of NAME.pool.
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
);
# These follow on a volume with an orphan file. The status is 1 then.
my @orphan_file = (
    qr/^Feature orphan_present is set but orphan file is clean\.$/,
    qr/^Clear\? yes$/,
    qr/^\S+: \*{5} FILE SYSTEM WAS MODIFIED \*{5}$/,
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
    my ($image, $task, $orphans) = @_;
    my ($status, $text, @other) = e2fsck('-fy', $image);
    for my $case (@{$cases{$task}}) {
        my ($exit, @wanted) = @$case;
        return if $status == $exit && same_lines(\@other, \@wanted);
        return
            if $orphans eq 'file'
            && $status == 1
            && same_lines(\@other, [@wanted, @orphan_file]);
    }
    die "e2fsck -fy gave status $status for $task:\n$text";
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
    my $text = qx(e2fsck $mode $image 2>&1);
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
        for (@sectors) {
            my ($at, $from) = split /:/;
            sysseek $disk, $at * $sector, 0 or die "$image: $!\n";
            syswrite($disk, substr $pool, $from * $sector, $sector) == $sector
                or die "$image: $!\n";
        }

        eval {
            repair($image, $task, $orphans) if $task ne 'Recovered';
            check($image, $task);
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
