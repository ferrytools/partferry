using Partferry.Core;
using Xunit;

namespace Partferry.Core.Tests;

public class ModelTests
{
    // Fictional sample in the exact shape the engine emits (see engine/src/model.rs).
    private const string SampleJson = """
    {"ok":true,"data":[{
      "number":0,"path":"\\\\.\\PhysicalDrive0","model":"Beispiel NVMe SSD 512GB","busType":"NVMe",
      "removable":false,"sizeBytes":512110190592,"sectorSize":512,"style":"gpt",
      "diskId":"11111111-2222-3333-4444-555555555555","isSystemDisk":true,
      "partitions":[
        {"number":1,"startBytes":1048576,"sizeBytes":104857600,"typeId":"C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
         "typeName":"EFI System","role":"efiSystem","name":"EFI system partition","active":false,"logical":false,
         "filesystem":"FAT32","label":null,"mountPoints":[],"freeBytes":null,"isSystem":false},
        {"number":3,"startBytes":122683392,"sizeBytes":510000000000,"typeId":"EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
         "typeName":"Basic Data","role":"data","name":"Basic data partition","active":false,"logical":false,
         "filesystem":"NTFS","label":"Windows","mountPoints":["C:\\"],"freeBytes":127500000000,"isSystem":true}
      ],
      "unallocated":[{"startBytes":510122683392,"sizeBytes":1048576}]
    }]}
    """;

    [Fact]
    public void Deserializes_engine_output()
    {
        var disks = EngineJson.Unwrap<List<Disk>>(SampleJson);
        var disk = Assert.Single(disks);
        Assert.Equal(PartitionStyle.Gpt, disk.Style);
        Assert.Equal("Datenträger 0", disk.Title);
        Assert.True(disk.IsSystemDisk);
        Assert.Equal(PartitionRole.EfiSystem, disk.Partitions[0].Role);
        Assert.Equal("C: Windows", disk.Partitions[1].Caption);
        Assert.Equal(0.75, disk.Partitions[1].UsedFraction!.Value, 3);
        Assert.False(disk.Unallocated[0].Logical);
    }

    [Fact]
    public void Segments_are_sorted_and_include_free_space()
    {
        var disk = EngineJson.Unwrap<List<Disk>>(SampleJson)[0];
        var segs = disk.Segments();
        Assert.Equal(3, segs.Count);
        Assert.True(segs.Zip(segs.Skip(1)).All(p => p.First.StartBytes < p.Second.StartBytes));
        Assert.True(segs[^1].IsFree);
    }

    [Fact]
    public void Engine_errors_become_exceptions()
    {
        var ex = Assert.Throws<EngineException>(() =>
            EngineJson.Unwrap<List<Disk>>("""{"ok":false,"error":"kaputt"}"""));
        Assert.Equal("kaputt", ex.Message);
    }

    [Theory]
    [InlineData(0UL, "0 B")]
    [InlineData(1536UL, "1,5 KB")]
    [InlineData(512110190592UL, "477 GB")]
    [InlineData(16106127360UL, "15,0 GB")]
    public void Formats_sizes_in_german(ulong bytes, string expected) =>
        Assert.Equal(expected, ByteSize.Format(bytes));
}
