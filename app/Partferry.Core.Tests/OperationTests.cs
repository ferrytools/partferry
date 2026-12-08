using System.Text.Json;
using Partferry.Core;
using Xunit;

namespace Partferry.Core.Tests;

public class OperationTests
{
    [Fact]
    public void Operations_serialize_in_engine_shape()
    {
        var json = JsonSerializer.Serialize(
            new[]
            {
                Operation.Create(1, 1048576, 2097152, "NTFS", "", "auto"),
                Operation.Resize(0, 5, 6),
            },
            EngineJson.Options);
        Assert.Equal(
            """[{"op":"create","disk":1,"startBytes":1048576,"sizeBytes":2097152,"filesystem":"NTFS","driveLetter":"auto"},{"op":"resize","disk":0,"startBytes":5,"newSizeBytes":6}]""",
            json);
    }

    [Fact]
    public void Plan_result_parses()
    {
        const string json = """
        {"ok":true,"data":{
          "disks":[{"number":1,"path":"\\\\.\\PhysicalDrive1","sizeBytes":8589934592,"sectorSize":512,"style":"gpt",
                    "isSystemDisk":false,"removable":false,
                    "partitions":[{"number":0,"startBytes":1048576,"sizeBytes":1073741824,"typeId":"EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
                                   "typeName":"Basic Data","role":"data","filesystem":"NTFS","mountPoints":[],"pending":"new"}],
                    "unallocated":[]}],
          "steps":[{"index":0,"description":"Neue Partition","warnings":["Achtung"]}],
          "error":null,
          "fingerprints":{"1":"Raw|-|8589934592"}
        }}
        """;
        var plan = EngineJson.Unwrap<PlanResult>(json);
        Assert.Equal(PendingChange.New, plan.Disks[0].Partitions[0].Pending);
        Assert.Equal("Achtung", Assert.Single(plan.Steps[0].Warnings));
        Assert.Null(plan.Error);
        Assert.Equal("Raw|-|8589934592", plan.Fingerprints[1]);
    }

    [Fact]
    public void Plan_file_roundtrip()
    {
        var file = new PlanFile
        {
            Operations = [Operation.Delete(2, 1048576)],
            Fingerprints = new() { [2] = "x" },
        };
        var back = JsonSerializer.Deserialize<PlanFile>(JsonSerializer.Serialize(file, EngineJson.Options), EngineJson.Options)!;
        Assert.Equal("delete", back.Operations[0].Op);
        Assert.Equal("x", back.Fingerprints[2]);
    }
}
