# Encode mkfs output without copying zero runs to the committed fixture.
use strict;
use warnings;

my ($raw, $packed) = @ARGV;
open my $input, '<:raw', $raw or die "$raw: $!\n";
my $size = -s $input;
die "invalid fixture size: $size\n" if $size < 4096 || $size > 64 * 1024 * 1024;
my $image = do { local $/; <$input> };
close $input or die "$raw: $!\n";

my @records;
while ($image =~ /[^\x00]/g) {
    my $start = $-[0];
    my $end = $image =~ /\x00{16,}/g ? $-[0] : $size;
    my $length = $end - $start;
    push @records, pack('Q<V', $start, $length) . substr($image, $start, $length);
    last if $end == $size;
}
die "too many fixture records\n" if @records > 1024;

open my $output, '>:raw', $packed or die "$packed: $!\n";
print {$output} pack('a8VVQ<Q<', 'AXSPARSE', 1, scalar(@records), $size, 0), @records;
close $output or die "$packed: $!\n";
printf "%s %d %d %d\n", $packed =~ m{([^/]+)$}, $size, scalar(@records), -s $packed;
