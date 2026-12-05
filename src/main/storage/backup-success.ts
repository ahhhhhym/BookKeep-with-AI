/** Versioned commit witness. No key, temporary path or caller-supplied timestamp crosses IPC. */
import {createHash,createPublicKey,generateKeyPairSync,sign,verify,type KeyObject} from 'node:crypto';
import {AppError} from '../../shared/errors';
import {isUuidV4} from '../../shared/validation';
import { existsSync, openSync, writeFileSync, fsyncSync, closeSync, fstatSync, readSync } from 'node:fs';
import path from 'node:path';
import {regularPath,readBoundedFile} from './safe-file';

export const SUCCESS_VERSION='bk-success.v1';
export const PREPARED_VERSION='bk-prepared.v2';
export const COMPLETION_VERSION='bk-completion.v2';
const PREPARED_MAGIC=Buffer.from('\nBK-PREPARED.v2\n','ascii');
const PORTABLE_MAGIC=Buffer.from('\nBK-PORTABLE.v2\n','ascii');
const MAGIC=Buffer.from('\nBK-SUCCESS.v1\n','ascii');
export interface BackupSuccess {
 readonly version:typeof SUCCESS_VERSION|typeof COMPLETION_VERSION; readonly backupId:string; readonly ledgerId:string;
 readonly kind:'manual'; readonly mutationId:string; readonly succeededAt:string; readonly payloadHash:string;
}
interface Seal {fact:BackupSuccess;signature:string}
export function backupSigningKey():{publicKey:string;privateKey:KeyObject}{
 const pair=generateKeyPairSync('ed25519');return {privateKey:pair.privateKey,publicKey:pair.publicKey.export({format:'der',type:'spki'}).toString('base64')};
}
const hash=(b:Buffer)=>createHash('sha256').update(b).digest('hex');
/** Build in memory only. Caller must commit verified registration before publishing these bytes. */
export function sealBackup(payload:Buffer,fact:Omit<BackupSuccess,'version'|'payloadHash'>,key:KeyObject):Buffer {
 const full:BackupSuccess={version:SUCCESS_VERSION,backupId:fact.backupId,ledgerId:fact.ledgerId,kind:fact.kind,mutationId:fact.mutationId,succeededAt:fact.succeededAt,payloadHash:hash(payload)};
 const seal:Seal={fact:full,signature:sign(null,Buffer.from(JSON.stringify(full)),key).toString('base64')};
 const json=Buffer.from(JSON.stringify(seal)),size=Buffer.alloc(4);size.writeUInt32BE(json.length);
 return Buffer.concat([payload,json,size,MAGIC]);
}
export interface SuccessManifest {successVersion?:string;backupKind?:string;verificationKey?:string;backupId:string;ledgerId:string;createdAt:string}
/** The manifest and the exact payload bytes are both bound. Absent legacy metadata proves no self success. */
export function verifyBackupSuccess(bytes:Buffer,m:SuccessManifest,allowPrepared=false):BackupSuccess|null {
 if(m.successVersion===PREPARED_VERSION){verifyPreparedBackup(bytes,m,allowPrepared);return null;}
 return verifySuccess(m,allowPrepared,bytes,part => hash(bytes.subarray(0,part)));
}

function verifySuccess(m:SuccessManifest,allowPrepared:boolean,tail:Buffer,digest:(length:number)=>string,fileSize=tail.length):BackupSuccess|null {
 const trailer=tail.subarray(-MAGIC.length).equals(MAGIC);
 if(m.successVersion===undefined){if(trailer||tail.subarray(-PREPARED_MAGIC.length).equals(PREPARED_MAGIC)||m.verificationKey!==undefined)throw new AppError('BACKUP_INVALID');return null;}
 if(m.successVersion!==SUCCESS_VERSION||m.backupKind!=='manual'||typeof m.verificationKey!=='string')throw new AppError('BACKUP_INVALID');
 if(!trailer){if(allowPrepared)return null;throw new AppError('BACKUP_INVALID',{details:{reason:'SUCCESS_WITNESS_MISSING'}});}
 try{
  const part=frameInfo(tail,MAGIC,fileSize)!;
  const seal=JSON.parse(part.json.toString('utf8')) as Seal,f=seal.fact;
  if(!f||Object.keys(f).sort().join(',')!=='backupId,kind,ledgerId,mutationId,payloadHash,succeededAt,version'||
   f.version!==SUCCESS_VERSION||f.kind!=='manual'||f.backupId!==m.backupId||f.ledgerId!==m.ledgerId||!isUuidV4(f.backupId)||!isUuidV4(f.ledgerId)||!isUuidV4(f.mutationId)||
   !canonicalInstant(f.succeededAt)||f.succeededAt<m.createdAt||
   f.payloadHash!==digest(part.payloadSize)||typeof seal.signature!=='string'||!signatureValid(f,seal.signature,m))throw Error();
  return f;
 }catch{throw new AppError('BACKUP_INVALID',{details:{reason:'SUCCESS_WITNESS_INVALID'}});}
}
export function backupPayloadSize(bytes:Buffer):number {
 if(bytes.subarray(-PREPARED_MAGIC.length).equals(PREPARED_MAGIC)){const end=bytes.length-PREPARED_MAGIC.length-4;return end-bytes.readUInt32BE(end);}
 if(!bytes.subarray(-MAGIC.length).equals(MAGIC))return bytes.length;
 const end=bytes.length-MAGIC.length-4;return end-bytes.readUInt32BE(end);
}

interface Preparation {version:typeof PREPARED_VERSION;backupId:string;ledgerId:string;kind:'manual';mutationId:string;preparedAt:string;payloadHash:string}
function frame(payload:Buffer,value:unknown,magic:Buffer):Buffer {
 const json=Buffer.from(JSON.stringify(value)),size=Buffer.alloc(4);size.writeUInt32BE(json.length);return Buffer.concat([payload,json,size,magic]);
}
function frameInfo(tail: Buffer, magic: Buffer, fileSize = tail.length): { payloadSize: number; json: Buffer } | null {
 if(!tail.subarray(-magic.length).equals(magic))return null;
 const end=tail.length-magic.length-4;
 if(end<0)throw new AppError('BACKUP_INVALID');
 const size=tail.readUInt32BE(end),start=end-size,payloadSize=fileSize-tail.length+start;
 if(size<1||size>8192||start<0||payloadSize<512)throw new AppError('BACKUP_INVALID');
 return {payloadSize,json:tail.subarray(start,end)};
}
function unframe(bytes:Buffer,magic:Buffer):{payload:Buffer;json:Buffer}|null {
 const part=frameInfo(bytes,magic);
 return part?{payload:bytes.subarray(0,part.payloadSize),json:part.json}:null;
}
function signatureValid(fact:unknown,signature:string,m:SuccessManifest):boolean {
 const key=createPublicKey({key:Buffer.from(m.verificationKey!,'base64'),format:'der',type:'spki'});
 return key.asymmetricKeyType==='ed25519'&&verify(null,Buffer.from(JSON.stringify(fact)),key,Buffer.from(signature,'base64'));
}
function canonicalInstant(value:string):boolean {return typeof value==='string'&&Number.isFinite(Date.parse(value))&&new Date(value).toISOString()===value;}
export function sealPreparedBackup(payload:Buffer,input:Omit<Preparation,'version'|'payloadHash'>,key:KeyObject):Buffer {
 const fact:Preparation={version:PREPARED_VERSION,...input,payloadHash:hash(payload)};
 return frame(payload,{fact,signature:sign(null,Buffer.from(JSON.stringify(fact)),key).toString('base64')},PREPARED_MAGIC);
}
export function verifyPreparedBackup(bytes:Buffer,m:SuccessManifest,allowUnsealed=false):Preparation|null {
 return verifyPreparation(m,allowUnsealed,()=>frameInfo(bytes,PREPARED_MAGIC),length=>hash(bytes.subarray(0,length)));
}
function verifyPreparation(m:SuccessManifest,allowUnsealed:boolean,readFrame:()=>ReturnType<typeof frameInfo>,digest:(length:number)=>string):Preparation|null {
 if(m.successVersion!==PREPARED_VERSION||m.backupKind!=='manual'||typeof m.verificationKey!=='string')throw new AppError('BACKUP_INVALID');
 try {
  const part=readFrame();if(!part){if(allowUnsealed)return null;throw Error();}
  const seal=JSON.parse(part.json.toString('utf8')) as {fact:Preparation;signature:string},f=seal.fact;
  if(!f||Object.keys(f).sort().join(',')!=='backupId,kind,ledgerId,mutationId,payloadHash,preparedAt,version'||f.version!==PREPARED_VERSION||f.kind!=='manual'||f.backupId!==m.backupId||f.ledgerId!==m.ledgerId||!isUuidV4(f.backupId)||!isUuidV4(f.ledgerId)||!isUuidV4(f.mutationId)||!canonicalInstant(f.preparedAt)||f.preparedAt<m.createdAt||f.payloadHash!==digest(part.payloadSize)||!signatureValid(f,seal.signature,m))throw Error();
  return f;
 }catch{throw new AppError('BACKUP_INVALID',{details:{reason:'PREPARATION_INVALID'}});}
}
/** Final time is observed by the main process AFTER the immutable data core is published and checked. */
export function completionCertificate(bytes:Buffer,m:SuccessManifest,succeededAt:string,key:KeyObject):Buffer {
 const prepared=verifyPreparedBackup(bytes,m)!;
 return completionCertificateForPreparation(prepared,hash(bytes),succeededAt,key);
}
export function verifyCompletionCertificate(certificate:Buffer,bytes:Buffer,m:SuccessManifest):BackupSuccess {
 return verifyCompletion(certificate,m,()=>verifyPreparedBackup(bytes,m)!,()=>hash(bytes));
}
function verifyCompletion(certificate:Buffer,m:SuccessManifest,prepared:()=>Preparation,archiveHash:()=>string):BackupSuccess {
 try{
  if(certificate.length>8192)throw Error();const p=prepared(),seal=JSON.parse(certificate.toString('utf8')) as Seal,f=seal.fact;
  if(!f||Object.keys(f).sort().join(',')!=='backupId,kind,ledgerId,mutationId,payloadHash,succeededAt,version'||f.version!==COMPLETION_VERSION||f.backupId!==p.backupId||f.ledgerId!==p.ledgerId||f.mutationId!==p.mutationId||f.kind!=='manual'||!canonicalInstant(f.succeededAt)||f.succeededAt<p.preparedAt||f.payloadHash!==archiveHash()||!signatureValid(f,seal.signature,m))throw Error();
  return f;
 }catch{throw new AppError('BACKUP_INVALID',{details:{reason:'COMPLETION_INVALID'}});}
}
export const completionPath=(file:string)=>file+'.completion.json';
export function readCompletion(file:string):Buffer {
 return readBoundedFile(regularPath(completionPath(file),path.dirname(file)),8192);
}
/** A damaged settlement log cannot make an independently verified data core unrestorable. */
export function readVerifiedCompletion(file:string,bytes:Buffer,m:SuccessManifest):BackupSuccess|null {
 if(!existsSync(completionPath(file)))return null;
 try{return verifyCompletionCertificate(readCompletion(file),bytes,m);}catch{return null;}
}
/** Write-once settlement log, never a replacement for a data-core operation. A torn log stays unverified. */
export function persistCompletion(file:string,certificate:Buffer):void {
 const target=regularPath(completionPath(file),path.dirname(file),false);
 if(certificate.length>8192)throw new AppError('BACKUP_INVALID');
 if(existsSync(target)){if(!readCompletion(file).equals(certificate))throw new AppError('BACKUP_INVALID');return;}
 const fd=openSync(target,'wx');try{writeFileSync(fd,certificate);fsyncSync(fd);}finally{closeSync(fd);}
}
/** Single-file transport only; original data core and log stay byte-for-byte immutable. */
export function portableBackupBytes(bytes:Buffer,certificate:Buffer|null):Buffer {
 if(unframe(bytes,PORTABLE_MAGIC))return bytes;
 return certificate?frame(bytes,JSON.parse(certificate.toString('utf8')),PORTABLE_MAGIC):bytes;
}
export function splitPortableBackup(bytes:Buffer):{bytes:Buffer;certificate:Buffer|null} {
 const part=unframe(bytes,PORTABLE_MAGIC);return part?{bytes:part.payload,certificate:part.json}:{bytes,certificate:null};
}

/** Hash the complete file, or exactly the specified prefix, with a reusable buffer. */
export function sha256FileRange(file: string, length?: number): string {
 if(length!==undefined&&(!Number.isSafeInteger(length)||length<0))throw new AppError('BACKUP_INVALID');
 const fd=openSync(file,'r');
 try {
  const digest=createHash('sha256'),chunk=Buffer.allocUnsafe(1024*1024);
  let remaining=length;
  while(remaining===undefined||remaining>0){
   const size=readSync(fd,chunk,0,remaining===undefined?chunk.length:Math.min(remaining,chunk.length),null);
   if(!size){
    if(remaining!==undefined)throw new AppError('BACKUP_INVALID');
    break;
   }
   digest.update(chunk.subarray(0,size));
   if(remaining!==undefined)remaining-=size;
  }
  return digest.digest('hex');
 }finally{closeSync(fd);}
}

function readBackupTail(file:string,magicLength:number):{size:number;tail:Buffer} {
 const fd=openSync(file,'r');
 try {
  const {size}=fstatSync(fd);
  const tail=Buffer.allocUnsafe(Math.min(size,8192+4+magicLength));
  let offset=0;
  while(offset<tail.length){
   const n=readSync(fd,tail,offset,tail.length-offset,size-tail.length+offset);
   if(!n)throw new AppError('BACKUP_INVALID');
   offset+=n;
  }
  return {size,tail};
 }finally{closeSync(fd);}
}

export function backupPayloadSizeFile(file:string):number {
 const {size,tail}=readBackupTail(file,Math.max(PREPARED_MAGIC.length,MAGIC.length));
 const magic=tail.subarray(-PREPARED_MAGIC.length).equals(PREPARED_MAGIC)?PREPARED_MAGIC:MAGIC;
 if(!tail.subarray(-magic.length).equals(magic))return size;
 const end=tail.length-magic.length-4;
 return size-tail.length+end-tail.readUInt32BE(end);
}

export function verifyPreparedBackupFile(file:string,m:SuccessManifest,allowUnsealed=false):Preparation|null {
 return verifyPreparation(m,allowUnsealed,()=>{
  const {size,tail}=readBackupTail(file,PREPARED_MAGIC.length);
  return frameInfo(tail,PREPARED_MAGIC,size);
 },length=>sha256FileRange(file,length));
}

export function verifyBackupSuccessFile(file:string,m:SuccessManifest,allowPrepared=false):BackupSuccess|null {
 if(m.successVersion===PREPARED_VERSION){verifyPreparedBackupFile(file,m,allowPrepared);return null;}
 const {size,tail}=readBackupTail(file,Math.max(PREPARED_MAGIC.length,MAGIC.length));
 return verifySuccess(m,allowPrepared,tail,length=>sha256FileRange(file,length),size);
}

function readFileCompletion(file:string,m:SuccessManifest,prepared:()=>Preparation,precomputedFileHash?:string):BackupSuccess|null {
 if(!existsSync(completionPath(file)))return null;
 try{return verifyCompletion(readCompletion(file),m,prepared,()=>precomputedFileHash??sha256FileRange(file));}
 catch{return null;}
}

export function readVerifiedCompletionFile(file:string,m:SuccessManifest,precomputedFileHash?:string):BackupSuccess|null {
 return readFileCompletion(file,m,()=>verifyPreparedBackupFile(file,m)!,precomputedFileHash);
}

/** Validate the data-core witness once, then check the optional settlement against it. */
export function inspectBackupWitnessFile(file:string,m:SuccessManifest,allowPrepared=false,precomputedFileHash?:string):BackupSuccess|null {
 if(m.successVersion!==PREPARED_VERSION)return verifyBackupSuccessFile(file,m,allowPrepared);
 const prepared=verifyPreparedBackupFile(file,m,allowPrepared);
 return prepared?readFileCompletion(file,m,()=>prepared,precomputedFileHash):null;
}

export function inspectPortableTrailerFile(file:string):{payloadSize:number;certificate:Buffer|null} {
 const {size,tail}=readBackupTail(file,PORTABLE_MAGIC.length);
 const part=frameInfo(tail,PORTABLE_MAGIC,size);
 return part?{payloadSize:part.payloadSize,certificate:part.json}:{payloadSize:size,certificate:null};
}

export function portableCompletionFrame(certificate:Buffer):Buffer {
 const size=Buffer.alloc(4);
 size.writeUInt32BE(certificate.length);
 return Buffer.concat([certificate,size,PORTABLE_MAGIC]);
}

/** Append the signed preparation to an unpublished private SQLite snapshot. */
export function appendPreparedBackupFile(
 file:string,input:Omit<Preparation,'version'|'payloadHash'>,payloadHash:string,key:KeyObject,
):void {
 const fact:Preparation={version:PREPARED_VERSION,...input,payloadHash};
 const trailer=frame(Buffer.alloc(0),{fact,signature:sign(null,Buffer.from(JSON.stringify(fact)),key).toString('base64')},PREPARED_MAGIC);
 const fd=openSync(file,'a');
 try{writeFileSync(fd,trailer);fsyncSync(fd);}finally{closeSync(fd);}
}

export function completionCertificateForPreparation(prepared:Preparation,archiveHash:string,succeededAt:string,key:KeyObject):Buffer {
 if(!canonicalInstant(succeededAt)||succeededAt<prepared.preparedAt)throw new AppError('BACKUP_FAILED',{details:{step:'completion-clock-unverified'}});
 const fact:BackupSuccess={version:COMPLETION_VERSION,backupId:prepared.backupId,ledgerId:prepared.ledgerId,kind:'manual',mutationId:prepared.mutationId,succeededAt,payloadHash:archiveHash};
 return Buffer.from(JSON.stringify({fact,signature:sign(null,Buffer.from(JSON.stringify(fact)),key).toString('base64')}));
}
